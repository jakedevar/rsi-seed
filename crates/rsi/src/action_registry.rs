//! Shared action identity, metadata, context, and availability policy.
//!
//! The App-free registry (descriptors, bindings, help routes and the
//! availability policy over a captured `ActionContext`) lives in
//! `rsi_tui_base::action_registry` (#4228 slice 3) and is re-exported here.
//! This module keeps what reads `App`, `OverlayState` or `LcAction`.

pub use rsi_tui_base::action_registry::*;

use uuid::Uuid;

use crate::app::App;
use crate::modalkit_types::LcAction;
use crate::settings::DaemonFeatureValue;
use crate::settings_keys::DAEMON_FEATURE_SECTIONS;
use crate::settings_registry::SettingsSection;
use crate::types::{InputMode, OverlayState, Pane, SettingsFocus};

#[derive(Debug, Clone, Copy, Default)]
struct SettingsRowFacts {
    exists: bool,
    editable: bool,
    deletable: bool,
    enableable: bool,
    numeric: bool,
    /// The one placeholder row an empty list shows (the "[+ add]" hint): the
    /// cursor rests on it, so navigation must stay available (#1021), but it
    /// is no object a row action could target.
    placeholder: bool,
}

fn daemon_feature_is_editable(entry: &crate::settings::DaemonFeatureEntry) -> bool {
    matches!(
        entry.value,
        DaemonFeatureValue::Bool(_) | DaemonFeatureValue::Cycle { .. }
    ) || matches!(
        entry.field.as_str(),
        "model_control_stop_all"
            | "sandbox_build_cache_dry_run"
            | "sandbox_build_cache_reclaim_now"
    )
        // A free-text value (a path, a URL, docker hosts, a model) opens the
        // daemon text editor on Enter (#3430).
        || crate::overlay::daemon_text_field(&entry.field).is_some()
}

fn settings_row_facts(app: &App) -> SettingsRowFacts {
    let index = app.settings_state.selected_index;
    let section = app.settings_state.section;
    let mut facts = SettingsRowFacts::default();
    if DAEMON_FEATURE_SECTIONS.contains(&section) {
        let rows = crate::settings_keys::daemon_feature_rows_for_section(app, section);
        if let Some((_, vec_idx)) = rows.get(index)
            && let Some(entry) = app.daemon_features.get(*vec_idx)
        {
            facts.exists = true;
            facts.editable = app.authoritative_config_ready() && daemon_feature_is_editable(entry);
            facts.numeric = crate::overlay::daemon_number_entry(entry);
        }
        return facts;
    }
    match section {
        SettingsSection::ThemeColors => {
            facts.exists = index < 20;
            facts.editable = facts.exists;
        }
        SettingsSection::Screen => {
            facts.exists = index < 6;
            facts.editable = facts.exists;
        }
        SettingsSection::TranscriptDefaults => {
            facts.exists = index < 3;
            facts.editable = facts.exists;
        }
        SettingsSection::InputPrompts => {
            facts.exists = index < 3;
            facts.editable = facts.exists;
        }
        SettingsSection::ApiProviders => {
            facts.exists = index < app.settings.custom_providers.len();
            facts.editable =
                facts.exists || (index == 0 && app.settings.custom_providers.is_empty());
            facts.deletable = facts.exists;
        }
        SettingsSection::SessionList => {
            facts.exists = index
                < crate::settings::NAVIGATOR_SETTINGS_ROW_COUNT + app.settings.card_fields.len();
            facts.editable = facts.exists;
        }
        SettingsSection::ModelRoles => {
            // One row per role: the count must follow `ModelRole::ALL`, or the
            // rows past a stale literal trap the cursor (#1021).
            facts.exists = index < crate::model_roles::ModelRole::ALL.len();
            // Only the classifier row is daemon-owned. The remaining actor
            // preferences retain their local UserSettings authority while a
            // bootstrap config request is pending or has failed.
            facts.editable = facts.exists && (index != 5 || app.authoritative_config_ready());
        }
        SettingsSection::ClaudeHooks => {
            facts.exists = index < app.cached_hook_rows.len();
            facts.editable = facts.exists || (index == 0 && app.cached_hook_rows.is_empty());
            facts.deletable = facts.exists;
        }
        SettingsSection::ClaudeSkills => {
            let count = app.cached_user_skills.as_ref().map_or(0, Vec::len);
            facts.exists = index < count;
            facts.editable = facts.exists;
            facts.deletable = facts.exists;
            facts.enableable = facts.exists;
        }
        SettingsSection::MemoryDreaming => {
            let count = crate::settings_keys::memory_dreaming_row_count();
            facts.exists = index < count;
            facts.editable = facts.exists
                && crate::settings_keys::daemon_feature_vec_index(app, section, index)
                    .is_none_or(|_| app.authoritative_config_ready());
        }
        SettingsSection::Satellites => {
            facts.exists = index < 2;
            facts.editable = facts.exists;
        }
        SettingsSection::SystemPrompt => {
            facts.exists = index == 0;
            facts.editable = facts.exists && app.authoritative_config_ready();
        }
        SettingsSection::Usage => {
            facts.exists = index < crate::model_control_stats::stats_row_count(app);
            facts.editable =
                facts.exists && crate::model_control_stats::stats_row_action(app, index).is_some();
        }
        SettingsSection::ProviderKeys => {
            let is_slot =
                index < rsi_common::provider_credentials::ProviderCredentialSlot::ALL.len();
            // #8583: use the count the list draws; a row left out here refuses `j`/`k`.
            facts.exists = index < crate::provider_credential_rows::provider_keys_live_count(app);
            facts.editable = is_slot;
            facts.deletable = is_slot;
        }
        SettingsSection::Budgets => {
            let count = app
                .cached_model_control_status
                .as_ref()
                .map_or(0, |status| status.policies.len());
            facts.exists = index < count;
            facts.editable = facts.exists || (index == 0 && count == 0);
            facts.deletable = facts.exists;
        }
        SettingsSection::McpServers => {
            // #7516: the operator's servers, then the discovered project servers.
            let count = crate::mcp_server_rows::mcp_row_count(app);
            facts.exists = index < count;
            facts.editable = facts.exists || (index == 0 && count == 0);
            facts.enableable = facts.exists;
        }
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
        | SettingsSection::AgentBuilds => {
            unreachable!("handled by the DAEMON_FEATURE_SECTIONS early return above")
        }
    }
    // #1380: a row the daemon's `served_methods` does not let be written
    // opens no form.
    let write = match section {
        SettingsSection::ApiProviders => {
            Some(crate::served_methods::DaemonFeature::CustomProvidersPut)
        }
        SettingsSection::ClaudeHooks => {
            Some(crate::served_methods::DaemonFeature::ClaudeHooksWrite)
        }
        SettingsSection::McpServers => Some(crate::served_methods::DaemonFeature::McpServersWrite),
        _ => None,
    };
    if write.is_some_and(|feature| !app.feature_offered(feature)) {
        facts.editable = false;
    }
    // An empty list still shows one placeholder row (its section's item count
    // is at least 1), and the cursor can rest on it.
    facts.placeholder = index == 0
        && !facts.exists
        && matches!(
            section,
            SettingsSection::ApiProviders
                | SettingsSection::Budgets
                | SettingsSection::ClaudeHooks
                | SettingsSection::ClaudeSkills
                | SettingsSection::McpServers
        );
    facts
}

fn focused_file_viewer_open(app: &App) -> bool {
    let session_id = match app.focused_pane() {
        Some(Pane::SessionDetail { session_id }) => *session_id,
        Some(Pane::SessionList {
            selected_session: Some(id),
            ..
        }) => *id,
        _ => return false,
    };
    app.sessions
        .get(&session_id)
        .is_some_and(|state| state.file_viewer.is_some())
}

fn populate_session_selection(context: &mut ActionContext, app: &App, session_id: Uuid) {
    context.selected_id = Some(session_id);
    context.selection_kind = ActionSelectionKind::Session;
    context.has_selection = true;
    let Some(state) = app.sessions.get(&session_id) else {
        return;
    };
    let session = &state.session;
    context.selected_session_kind = Some(session.session_kind);
    context.selected_session_status = Some(session.status);
    context.selected_session_pinned = session.pinned_at.is_some();
    context.selected_session_leaf = rsi_common::types::is_leaf_kind(session.session_kind);
    context.selected_session_container = rsi_common::types::is_container_kind(session.session_kind);
    context.selected_session_has_lead = session.lead_session_id.is_some();
}

/// Capture an `ActionContext` from the live application. The context type lives
/// in `rsi_tui_base` (#4228 slice 3), so its `App` constructor is this trait:
/// import it to call `ActionContext::from_app(app)`.
pub trait ActionContextFromApp {
    fn from_app(app: &App) -> Self;
}

impl ActionContextFromApp for ActionContext {
    fn from_app(app: &App) -> Self {
        let source_overlay = app.focused_input_overlay().or_else(|| {
            if matches!(app.overlay, OverlayState::KeybindingsHelp { .. }) {
                app.previous_overlay()
            } else {
                Some(&app.overlay)
            }
        });
        let physical_pane = pane_kind(
            app.active_tab()
                .layout
                .find_pane(app.active_tab().focused_pane),
        );
        let interaction_pane = pane_kind(app.focused_pane());
        let input_mode = app.input_mode;
        let mut context = Self {
            input_mode,
            connected: app.poll.connected,
            authoritative_config_ready: app.authoritative_config_ready(),
            storage_refresh_in_flight: app.storage_refresh_in_flight(),
            batch_fetch_supported: app.poll.batch_fetch_supported,
            push_supported: app.poll.push_supported,
            memory_search_supported: app.poll.memory_search_supported,
            sandbox_supported: app.poll.sandbox_supported,
            hidden_features: crate::served_methods::HiddenFeatures::for_socket(
                app.client.socket_path(),
            ),
            physical_pane,
            interaction_pane,
            active_tab_index: app.active_tab,
            project_id: app.active_tab().project_id,
            hierarchy_descended: !app.active_tab().descent_path.is_empty(),
            help_search_active: matches!(
                app.overlay,
                OverlayState::KeybindingsHelp {
                    search_active: true,
                    ..
                }
            ),
            mode: match input_mode {
                InputMode::Normal => ActionMode::Normal,
                InputMode::Search => ActionMode::Search,
                InputMode::Input | InputMode::Command => ActionMode::Text,
            },
            ..Self::default()
        };

        match app.focused_pane() {
            Some(Pane::SessionList {
                selected_session,
                active_zone,
                ..
            }) => {
                context.surface = ActionSurface::SessionList;
                context.origin = HelpOrigin::SessionList;
                context.focus = if physical_pane == ActionPane::SessionDetail {
                    ActionFocus::DetailListProxy
                } else {
                    ActionFocus::SessionList
                };
                context.session_list_zone = Some(*active_zone);
                if let Some(selected_id) = selected_session {
                    populate_session_selection(&mut context, app, *selected_id);
                }
            }
            Some(Pane::SessionDetail { session_id }) => {
                context.origin = HelpOrigin::SessionDetail;
                context.focus = ActionFocus::SessionDetail;
                let input_is_empty_normal = app.sessions.get(session_id).is_some_and(|state| {
                    state.input_bar.surface.mode == crate::types::PopupMode::Normal
                        && !state.input_bar.surface.has_content()
                });
                let selected_list_id = app.selected_session_id_from_list();
                context.session_detail_actions_available = input_is_empty_normal
                    && context.mode == ActionMode::Normal
                    && selected_list_id.is_some();
                if !input_is_empty_normal
                    && app.sessions.get(session_id).is_some_and(|state| {
                        state.input_bar.surface.mode == crate::types::PopupMode::Insert
                    })
                {
                    context.mode = ActionMode::Text;
                }
                if let Some(selected_id) =
                    selected_list_id.filter(|_| context.session_detail_actions_available)
                {
                    populate_session_selection(&mut context, app, selected_id);
                } else {
                    populate_session_selection(&mut context, app, *session_id);
                }
            }
            Some(Pane::Settings) => {
                let facts = settings_row_facts(app);
                context.surface = ActionSurface::Settings;
                context.origin = match app.settings_state.focus {
                    SettingsFocus::Categories => HelpOrigin::SettingsCategories,
                    SettingsFocus::Items => HelpOrigin::SettingsItems,
                };
                context.focus = match app.settings_state.focus {
                    SettingsFocus::Categories => ActionFocus::SettingsCategories,
                    SettingsFocus::Items => ActionFocus::SettingsItems,
                };
                context.has_selection = facts.exists || facts.placeholder;
                context.selection_kind = if facts.exists {
                    ActionSelectionKind::SettingRow
                } else {
                    ActionSelectionKind::None
                };
                context.settings_selected_index = app.settings_state.selected_index;
                context.settings_category = app.settings_state.section;
                context.settings_focus = app.settings_state.focus;
                context.settings_row_exists = facts.exists;
                context.settings_row_editable = facts.editable;
                context.settings_row_deletable = facts.deletable;
                context.settings_row_enableable = facts.enableable;
                context.settings_row_numeric = facts.numeric;
                context.settings_pending = crate::settings_staging::pending_count(app);
                if app.settings_state.section == SettingsSection::ThemeColors {
                    context.selected_theme_role =
                        crate::settings_keys::theme_role_for_settings_index(
                            app.settings_state.selected_index,
                        );
                    context.selected_theme_role_overridden =
                        context.selected_theme_role.is_some_and(|role| {
                            crate::ui::theme::get_theme_role_override(role).is_some()
                        });
                }
            }
            Some(Pane::PromptCreator) => {
                context.origin = HelpOrigin::PromptCreator;
                context.focus = ActionFocus::PromptCreator;
            }
            Some(Pane::Issues(state)) => {
                context.surface = ActionSurface::IssueTracker;
                context.origin = HelpOrigin::IssueTracker;
                context.focus = ActionFocus::IssueList;
                context.issue_loading = matches!(
                    state.load_state(match state.active_tab {
                        crate::types::IssueWorkspaceTab::Local => {
                            state.local_data_kind()
                        }
                    }),
                    crate::types::IssueWorkspaceLoadState::Loading
                );
                context.issue_tab = Some(state.active_tab);
                context.issue_board = state.board_view();
                context.issue_stale_editor = state
                    .transient
                    .editor
                    .as_ref()
                    .is_some_and(|editor| editor.stale_conflict);
                context.issue_form_selectable =
                    state
                        .transient
                        .editor
                        .as_ref()
                        .is_some_and(|editor| match editor.mode {
                            crate::types::IssueEditorMode::Filter => {
                                // Field 1 is the search: Enter applies it (#2381).
                                matches!(editor.active_field, 0 | 1 | 4 | 8)
                            }
                            crate::types::IssueEditorMode::Status { .. } => true,
                            crate::types::IssueEditorMode::Dependency { .. } => {
                                editor.active_field == 0
                                    || (editor.active_field == 2
                                        && !editor.dependency_candidates.is_empty())
                            }
                            crate::types::IssueEditorMode::Create
                            | crate::types::IssueEditorMode::Edit { .. } => false,
                        });
                context.issue_retry_pending = state.transient.pending_mutation.is_some();
                context.issue_inspector = state.focus
                    == crate::types::IssueWorkspaceFocus::Inspector
                    && match state.active_tab {
                        crate::types::IssueWorkspaceTab::Local => state.local.inspector_open,
                    };
                context.has_selection = match state.active_tab {
                    crate::types::IssueWorkspaceTab::Local => {
                        state.local.selected_issue_id.is_some()
                    }
                };
                context.selection_kind = if context.has_selection {
                    ActionSelectionKind::Issue
                } else {
                    ActionSelectionKind::None
                };
                context.mode = if state.transient.cancel_confirmation.is_some() {
                    ActionMode::PendingDelete
                } else if state.transient.archive_confirmation.is_some() {
                    ActionMode::PendingArchive
                } else if state.transient.pending_yank {
                    ActionMode::PendingYank
                } else if state.transient.pending_jump {
                    ActionMode::PendingJump
                } else if state.transient.editor.is_some() {
                    ActionMode::Text
                } else {
                    ActionMode::Normal
                };
                if state.active_tab == crate::types::IssueWorkspaceTab::Local {
                    context.selected_id = state.local.selected_issue_id;
                    if let Some(issue_id) = state.local.selected_issue_id
                        && let Some(row) =
                            state.transient.current_page.as_ref().and_then(|page| {
                                page.rows.iter().find(|row| row.issue.id == issue_id)
                            })
                    {
                        context.selected_issue_status = Some(match row.issue.status {
                            rsi_common::types::IssueStatus::Open
                            | rsi_common::types::IssueStatus::InProgress => {
                                ActionIssueStatus::Active
                            }
                            rsi_common::types::IssueStatus::Closed
                            | rsi_common::types::IssueStatus::Cancelled => {
                                ActionIssueStatus::Terminal
                            }
                        });
                        context.selected_issue_archived = Some(row.issue.archived_at.is_some());
                    } else if state.board_view()
                        && let Some(card) = state.local.selected_issue_id.and_then(|issue_id| {
                            crate::types::issue_board_card(
                                state.transient.board.as_ref()?,
                                issue_id,
                            )
                        })
                    {
                        // #5433: board cards are never archived.
                        context.selected_issue_status = Some(match card.status {
                            rsi_common::types::IssueStatus::Open
                            | rsi_common::types::IssueStatus::InProgress => {
                                ActionIssueStatus::Active
                            }
                            rsi_common::types::IssueStatus::Closed
                            | rsi_common::types::IssueStatus::Cancelled => {
                                ActionIssueStatus::Terminal
                            }
                        });
                        context.selected_issue_archived = Some(false);
                    }
                }
            }
            None => {}
        }

        // The model dropdown widget intercepts every key ahead of any overlay
        // (`overlay::handle_overlay_key`), so it owns help while open.
        if app.model_dropdown.open {
            context.origin = HelpOrigin::OverlayClass(OverlayHelpClass::ModelPicker);
            context.surface = ActionSurface::Other;
            context.mode = ActionMode::Text;
            context.overlay_blocks_normal_actions = true;
            return context;
        }

        match source_overlay {
            Some(OverlayState::None) => {
                // The per-session file viewer consumes keys ahead of the
                // input bar and Vim machine (`file_viewer::handle_file_viewer_key`).
                if focused_file_viewer_open(app) {
                    context.origin = HelpOrigin::OverlayClass(OverlayHelpClass::FileViewer);
                    context.surface = ActionSurface::Other;
                    context.mode = ActionMode::Text;
                    context.overlay_blocks_normal_actions = true;
                }
            }
            // A prompt's own model dropdown intercepts keys before prompt
            // editing (`overlay::handle_overlay_prompt_keys` and the
            // input-overlay stack path), so it owns help while open.
            Some(OverlayState::Prompt { model_dropdown, .. }) if model_dropdown.open => {
                context.origin = HelpOrigin::OverlayClass(OverlayHelpClass::ModelPicker);
                context.surface = ActionSurface::Other;
                context.mode = ActionMode::Text;
                context.overlay_blocks_normal_actions = true;
            }
            Some(OverlayState::Prompt {
                surface,
                purpose,
                launch,
                ..
            }) => {
                context.origin = HelpOrigin::OverlayClass(prompt_help_class(purpose, launch.open));
                context.overlay_blocks_normal_actions = true;
                if surface.mode == crate::types::PopupMode::Insert {
                    context.mode = ActionMode::Text;
                }
            }
            Some(OverlayState::ScheduleBrowser {
                jobs,
                selected_index,
                loading,
                pending_delete,
                ..
            }) => {
                context.surface = ActionSurface::ScheduleBrowser;
                context.origin = HelpOrigin::ScheduleBrowser;
                context.focus = ActionFocus::ScheduleList;
                context.schedule_loading = *loading;
                context.has_selection = jobs.get(*selected_index).is_some();
                context.selection_kind = if context.has_selection {
                    ActionSelectionKind::ScheduledJob
                } else {
                    ActionSelectionKind::None
                };
                if let Some(job) = jobs.get(*selected_index) {
                    context.selected_id = Some(job.id);
                    context.selected_schedule_enabled = Some(job.enabled);
                }
                if *pending_delete {
                    context.mode = ActionMode::PendingDelete;
                }
                return context;
            }
            Some(OverlayState::ThemeRoleEditor {
                role, committed, ..
            }) => {
                context.surface = ActionSurface::ThemeRoleEditor;
                context.origin = HelpOrigin::ThemeRoleEditor;
                context.focus = if *committed {
                    ActionFocus::ThemeRoleCommitted
                } else {
                    ActionFocus::ThemeRoleInput
                };
                context.role_editor_text_entry = !*committed;
                if !*committed {
                    context.mode = ActionMode::RoleEdit;
                }
                context.has_selection = true;
                context.selection_kind = ActionSelectionKind::ThemeRole;
                context.selected_theme_role = Some(*role);
                context.selected_theme_role_overridden =
                    crate::ui::theme::get_theme_role_override(*role).is_some();
                return context;
            }
            Some(overlay) => {
                context.origin = match overlay_help_routing(app, overlay) {
                    HelpRouting::Routed(class) => HelpOrigin::OverlayClass(class),
                    HelpRouting::Exempt(exemption) => HelpOrigin::OverlayExempt(exemption),
                };
                context.surface = ActionSurface::Other;
                context.mode = ActionMode::Text;
                context.overlay_blocks_normal_actions = true;
            }
            _ => {}
        }
        context
    }
}

/// The complete help reference, grouped in the same chapter order as the manual.
/// Most descriptors remain available here even when hidden from contextual help;
/// recent-file slots are omitted from both help views.
#[must_use]
pub fn all_commands_sections(context: &ActionContext) -> Vec<(String, Vec<String>)> {
    use crate::manual::model::MANUAL_CHAPTERS;
    let mut sections = Vec::new();
    for chapter in MANUAL_CHAPTERS {
        let mut rows = Vec::new();
        for descriptor in ACTION_DESCRIPTORS
            .iter()
            .filter(|descriptor| descriptor.id != ActionId::OpenRecentFile)
            .filter(|descriptor| chapter.categories.contains(&descriptor.category))
            .filter(|descriptor| !hidden_by_daemon(descriptor, context))
        {
            let marker = if matches!(
                availability(descriptor, context),
                ActionAvailability::Available(_)
            ) {
                '●'
            } else {
                '○'
            };
            let keys = descriptor
                .bindings
                .iter()
                .map(|binding| format!("{:?}: {}", binding.route, binding.sequence))
                .collect::<Vec<_>>()
                .join(", ");
            let argument = match descriptor.command_argument {
                CommandArgument::None => "",
                CommandArgument::Optional => " [arg]",
                CommandArgument::Required => " <arg>",
            };
            let aliases = descriptor
                .command_aliases
                .iter()
                .map(|alias| format!(":{alias}{argument}"))
                .collect::<Vec<_>>()
                .join(", ");
            rows.push(format!(
                "{marker} {}  {}  {} — {}",
                descriptor.label, keys, aliases, descriptor.summary
            ));
        }
        if !rows.is_empty() {
            sections.push((chapter.title.to_string(), rows));
        }
    }
    for route in OVERLAY_HELP_ROUTES {
        sections.push((
            format!("Overlay · {}", route.title),
            route
                .entries()
                .map(|entry| format!("{}  {}", entry.keys, entry.label))
                .collect(),
        ));
    }
    for table in crate::key_tables::KEY_TABLES {
        sections.push((
            format!("Raw keys · {}", table.title),
            (table.rows)()
                .into_iter()
                .map(|row| format!("{} [{}]  {}", row.chord, row.context, row.effect))
                .collect(),
        ));
    }
    sections.push((
        "File viewer commands".to_string(),
        crate::file_viewer_commands::FILE_VIEWER_COMMAND_DOCS
            .iter()
            .map(|doc| format!(":{}  {}", doc.example, doc.summary))
            .collect(),
    ));
    sections
}

/// The later feature an application action needs (#1380), for the keys and
/// commands that reach `dispatch_lc_action` without a registry request. The
/// daemon's `served_methods` takes the feature away when it lacks a method.
#[must_use]
pub fn feature_of_lc_action(action: &LcAction) -> Option<crate::served_methods::DaemonFeature> {
    use crate::served_methods::DaemonFeature;
    let feature = match action {
        LcAction::DowngradeOperatorPause | LcAction::ClearOperatorPause => {
            DaemonFeature::OperatorPause
        }
        LcAction::ClearProviderUsageHold => DaemonFeature::UsageHold,
        LcAction::RotateSession => DaemonFeature::RotateSession,
        LcAction::AbandonRotation(_) => DaemonFeature::AbandonRotation,
        LcAction::ToggleRotationDisabled => DaemonFeature::ToggleRotation,
        LcAction::ExternalReports(_) => DaemonFeature::ExternalReports,
        LcAction::OpenSeedMemory => DaemonFeature::SeedMemory,
        LcAction::LaunchIntake(_) => DaemonFeature::Intake,
        LcAction::OpenRatingOverlay | LcAction::RateSession(_) => DaemonFeature::SessionRating,
        LcAction::CreateGroup | LcAction::CreateEpic => DaemonFeature::CreateContainer,
        LcAction::OpenPromptCreator => DaemonFeature::PromptFiles,
        LcAction::OpenScheduleBrowser => DaemonFeature::ScheduleBrowse,
        LcAction::OpenSettingsAt(SettingsSection::ClaudeHooks) => DaemonFeature::ClaudeHooksRead,
        LcAction::OpenSettingsAt(SettingsSection::ClaudeSkills) => DaemonFeature::ClaudeSkillsRead,
        _ => return None,
    };
    Some(feature)
}

pub fn request_from_lc_action(action: &LcAction) -> Option<ActionRequest> {
    let id = match action {
        LcAction::ToggleKeybindingsHelp => ActionId::ContextHelp,
        LcAction::EnterSession => ActionId::Open,
        LcAction::EnterSearch => ActionId::Search,
        LcAction::RefreshNavigation => ActionId::Refresh,
        LcAction::OpenThemePicker => ActionId::OpenThemePicker,
        LcAction::OpenIssuesWorkspace => ActionId::OpenIssuesWorkspace,
        LcAction::OpenIssueNumber(_) => ActionId::OpenIssueNumber,
        LcAction::InterruptSession => ActionId::InterruptSession,
        LcAction::HardInterruptSession => ActionId::HardInterruptSession,
        LcAction::DowngradeOperatorPause => ActionId::DowngradeOperatorPause,
        LcAction::ClearOperatorPause => ActionId::ClearOperatorPause,
        LcAction::ClearProviderUsageHold => ActionId::ClearProviderUsageHold,
        LcAction::QuickContinue => ActionId::ContinueSession,
        LcAction::TogglePinSession => ActionId::TogglePin,
        LcAction::ArchiveSession => ActionId::ArchiveSession,
        LcAction::UnarchiveSession => ActionId::UnarchiveSession,
        LcAction::AscendContainer => ActionId::AscendHierarchy,
        _ => return None,
    };
    Some(ActionRequest::plain(id))
}

/// Help class of a prompt overlay: its settings side, a new-session prompt,
/// or a continue prompt. Mirrors `overlay::launch_settings` key routing.
#[must_use]
pub fn prompt_help_class(
    purpose: &crate::types::PromptPurpose,
    settings_open: bool,
) -> OverlayHelpClass {
    if matches!(purpose, crate::types::PromptPurpose::ContinueSession(_)) {
        OverlayHelpClass::ContinuePrompt
    } else if settings_open && crate::overlay::launch_settings::has_settings_side(purpose) {
        OverlayHelpClass::LaunchSettings
    } else {
        OverlayHelpClass::LaunchPrompt
    }
}

/// Mirrors `create_entity_form::handle_create_entity_form_key` routing. Takes
/// the destructured form fields, so it cannot be handed another overlay.
fn create_entity_help_class(
    model_dropdown_open: bool,
    focused_field: crate::types::CreateEntityField,
    insert_mode: bool,
    body_mode: crate::types::PopupMode,
) -> OverlayHelpClass {
    use crate::types::{CreateEntityField, PopupMode};
    use OverlayHelpClass as C;
    if model_dropdown_open {
        return C::ModelPicker;
    }
    match focused_field {
        CreateEntityField::Body if body_mode == PopupMode::Insert => C::CreateEntityInsert,
        CreateEntityField::Body => C::CreateEntityBody,
        CreateEntityField::Topology => C::CreateEntityTopology,
        CreateEntityField::Name | CreateEntityField::Tag if insert_mode => C::CreateEntityInsert,
        _ => C::CreateEntityNormal,
    }
}

/// Mirrors the manager surface's sub-mode and section routing.
fn manager_help_routing(
    surface: &rsi_tui_base::overlay::manager_v2::ManagerSurface,
) -> HelpRouting {
    let policy = surface.policy.as_ref();
    manager_routing(
        surface.section,
        surface.ledger.answer.is_some() || policy.is_some_and(|policy| policy.edit.is_some()),
        policy.is_some_and(|policy| policy.picker.is_some()),
    )
}

/// Manager routing from the facts `manager_help_routing` extracts: the
/// section, whether a text entry (decision answer or policy field edit) is
/// open, and whether the policy launch-choice catalog picker is open.
const fn manager_routing(
    section: rsi_tui_base::overlay::manager_v2::ManagerSection,
    text_entry: bool,
    catalog_picker: bool,
) -> HelpRouting {
    use rsi_tui_base::overlay::manager_v2::ManagerSection;
    if text_entry {
        return HelpRouting::Routed(OverlayHelpClass::ManagerTextEntry);
    }
    match section {
        ManagerSection::Decisions => HelpRouting::Routed(OverlayHelpClass::ManagerDecisions),
        ManagerSection::Policy if catalog_picker => {
            HelpRouting::Exempt(OverlayHelpExemption::ManagerCatalogPicker)
        }
        ManagerSection::Policy => HelpRouting::Routed(OverlayHelpClass::ManagerPolicy),
        ManagerSection::Board | ManagerSection::Inbox | ManagerSection::Inspect(_) => {
            HelpRouting::Routed(OverlayHelpClass::ManagerBoard)
        }
    }
}

/// The help class of a graph review overlay by its mode.
fn graph_help_class(mode: crate::types::GraphMode, empty: bool) -> OverlayHelpClass {
    use crate::types::GraphMode;
    match mode {
        GraphMode::EditField { .. } => OverlayHelpClass::GraphEditField,
        GraphMode::Picker { .. } => OverlayHelpClass::GraphPicker,
        _ if empty => OverlayHelpClass::GraphEmpty,
        mode if mode.shows_detail_panel() => OverlayHelpClass::GraphDetail,
        _ => OverlayHelpClass::GraphNavigate,
    }
}

/// Total help routing for an overlay state.
#[allow(clippy::too_many_lines)] // One arm per `OverlayState` variant, no wildcard.
pub fn overlay_help_routing(app: &App, overlay: &OverlayState) -> HelpRouting {
    use HelpRouting::{Exempt, Routed};
    use OverlayHelpClass as C;
    use OverlayHelpExemption as X;
    match overlay {
        OverlayState::None => Exempt(X::NoOverlay),
        OverlayState::CreateEntityForm {
            model_dropdown,
            focused_field,
            insert_mode,
            body,
            ..
        } => Routed(create_entity_help_class(
            model_dropdown
                .as_ref()
                .is_some_and(|dropdown| dropdown.open),
            *focused_field,
            *insert_mode,
            body.mode,
        )),
        OverlayState::SortPicker { .. } => Routed(C::SortPicker),
        OverlayState::ThemePicker { .. } => Routed(C::ThemePicker),
        OverlayState::ProjectPicker { .. } => Routed(C::ProjectPicker),
        OverlayState::ParentPicker { .. } => Routed(C::ParentPicker),
        OverlayState::FileExplorer(explorer) if explorer.finder.active => {
            Routed(C::FileExplorerFinder)
        }
        OverlayState::FileExplorer(explorer)
            if !explorer.explorer_focused && explorer.prompt.is_none() =>
        {
            Routed(C::FileExplorerViewerFocus)
        }
        OverlayState::FileExplorer(..) => Routed(C::FileExplorer),
        OverlayState::Telescope { .. } => Routed(C::Telescope),
        OverlayState::CommandPalette { .. } => Routed(C::CommandPalette),
        OverlayState::HarnessManagerScope(..) => Routed(C::ManagerScope),
        OverlayState::HarnessManagerV2(surface) => manager_help_routing(surface),
        OverlayState::NotificationBrowser { .. } => Routed(C::Notifications),
        OverlayState::RecentCompletions { .. } => Routed(C::RecentCompletions),
        OverlayState::QuestionModal { mode, .. } => {
            if *mode == crate::types::PopupMode::Insert {
                Routed(C::QuestionInsert)
            } else {
                Routed(C::QuestionNormal)
            }
        }
        OverlayState::TrashBrowser { .. } => Routed(C::TrashBrowser),
        OverlayState::SourceWorktreeSettlement(state) => {
            if state.authorization_active {
                Exempt(X::SettlementAuthorization)
            } else {
                Routed(C::SettlementBrowser)
            }
        }
        OverlayState::SatelliteRegistry(..) => Exempt(X::SatelliteBrowser),
        OverlayState::ManagerTree(..) => Exempt(X::ManagerTree),
        OverlayState::Fleet(s) => Routed(if s.editing {
            C::FleetFilter
        } else if s.sorting {
            C::FleetSort
        } else if s.focus_groups {
            C::FleetGroups
        } else {
            C::Fleet
        }),
        OverlayState::StandingDirectives(..) => Routed(C::StandingDirectives),
        OverlayState::GlobalManagerWorkspace(..) => Routed(C::GlobalManagerWorkspace),
        OverlayState::GlobalDashboard(..) => Routed(C::GlobalDashboard),
        OverlayState::OperatorNotices(..) => Routed(C::OperatorNotices),
        OverlayState::TopologyExperiments(..) => Routed(C::TopologyExperiments),
        OverlayState::GraphReview { mode, draft_id, .. } => Routed(graph_help_class(
            *mode,
            app.graph_drafts
                .get(draft_id)
                .is_none_or(|draft| draft.workflow.nodes.is_empty()),
        )),
        OverlayState::ProjectForm { .. } => Routed(C::ProjectForm),
        OverlayState::ProviderForm { .. } => Routed(C::ProviderForm),
        OverlayState::ProviderCredentialForm { .. } => Routed(C::ProviderCredentialForm),
        OverlayState::HookForm { .. } => Routed(C::HookForm),
        OverlayState::HookConflictPrompt { .. } => Routed(C::HookConflict),
        OverlayState::BudgetPolicyForm { .. } => Routed(C::BudgetPolicyForm),
        OverlayState::ScheduleForm { .. } => Routed(C::ScheduleForm),
        OverlayState::RenameSession { .. } => Routed(C::RenameSession),
        OverlayState::TextAreaBgEditor { .. } => Routed(C::TextAreaBgEditor),
        OverlayState::DaemonTextEditor { .. } => Routed(C::DaemonTextEditor),
        OverlayState::PromptPreview { .. } => Routed(C::PromptPreview),
        OverlayState::SkillPreview { .. } => Routed(C::SkillPreview),
        OverlayState::TodoPopup(..) => Routed(C::TodoPopup),
        OverlayState::Diagnostics => Routed(C::Diagnostics),
        OverlayState::SessionInfoPanel { .. } => Routed(C::SessionInfo),
        OverlayState::RatingOverlay { .. } => Routed(C::Rating),
        OverlayState::ModelSwitch(..) => Routed(C::ModelSwitch),
        OverlayState::SandboxDiff(..) => Routed(C::SandboxDiff),
        OverlayState::SeedMemory(inspector) if inspector.correcting.is_some() => {
            Routed(C::SeedMemoryCorrect)
        }
        OverlayState::SeedMemory(..) => Routed(C::SeedMemory),
        OverlayState::Terminal => Routed(C::Terminal),
        OverlayState::MemorySearch { .. } => Routed(C::MemorySearch),
        OverlayState::AiCommand { .. } => Routed(C::AiCommand),
        OverlayState::AiChat { .. } => Routed(C::AiChat),
        OverlayState::Dialectic { .. } => Routed(C::Dialectic),
        OverlayState::InputModal { .. } => Routed(C::InputModal),
        OverlayState::McpServerForm { .. } | OverlayState::McpServerSecretForm { .. } => {
            Routed(C::InputModal)
        }
        // A prompt's own model dropdown intercepts keys before prompt editing.
        OverlayState::Prompt { model_dropdown, .. } if model_dropdown.open => {
            Routed(C::ModelPicker)
        }
        OverlayState::Prompt {
            purpose, launch, ..
        } => Routed(prompt_help_class(purpose, launch.open)),
        OverlayState::ScheduleBrowser { .. } => {
            Exempt(X::RegistryRoute(RegistryOverlayRoute::ScheduleBrowser))
        }
        OverlayState::ThemeRoleEditor { .. } => {
            Exempt(X::RegistryRoute(RegistryOverlayRoute::ThemeRoleEditor))
        }
        OverlayState::KeybindingsHelp { .. } => Exempt(X::HelpItself),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SessionListZone;
    use crate::ui::theme_roles::ThemeRole;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::collections::BTreeSet;

    /// T11c: `OverlayHelpClass::ALL` is exhaustive (guarded by `index()`).
    #[test]
    fn overlay_help_class_all_is_exhaustive() {
        for (position, class) in OverlayHelpClass::ALL.iter().enumerate() {
            assert_eq!(class.index(), position, "{class:?} out of place in ALL");
        }
        let max_index = OverlayHelpClass::ALL
            .iter()
            .map(|class| class.index())
            .max()
            .expect("classes exist");
        assert_eq!(OverlayHelpClass::ALL.len(), max_index + 1);
    }

    /// T11d: `OverlayHelpExemption::ALL` is exhaustive (guarded by `index()`).
    #[test]
    fn overlay_help_exemption_all_is_exhaustive() {
        for (position, exemption) in OverlayHelpExemption::ALL.iter().enumerate() {
            assert_eq!(
                exemption.index(),
                position,
                "{exemption:?} out of place in ALL"
            );
        }
        let max_index = OverlayHelpExemption::ALL
            .iter()
            .map(|exemption| exemption.index())
            .max()
            .expect("exemptions exist");
        assert_eq!(OverlayHelpExemption::ALL.len(), max_index + 1);
    }

    #[test]
    fn every_overlay_help_class_has_one_route_with_a_close_key_and_an_action() {
        let classes = OverlayHelpClass::ALL;
        assert_eq!(classes.len(), OVERLAY_HELP_ROUTES.len());
        for &class in classes {
            assert_eq!(
                OVERLAY_HELP_ROUTES
                    .iter()
                    .filter(|route| route.class == class)
                    .count(),
                1,
                "{class:?} needs exactly one catalog route"
            );
            let Some(route) = overlay_help_route(class) else {
                panic!("{class:?} has no catalog route");
            };
            assert_eq!(HelpOrigin::OverlayClass(class).title(), route.title);
            assert!(
                route
                    .entries()
                    .any(|entry| entry.role == OverlayHelpRole::Close),
                "{class:?} help lists a close key"
            );
            assert!(
                route
                    .entries()
                    .any(|entry| entry.role != OverlayHelpRole::Close),
                "{class:?} help lists an overlay action"
            );
            for entry in route.entries() {
                assert!(!entry.keys.trim().is_empty(), "{class:?} has a keyless row");
                assert!(
                    !entry.label.trim().is_empty(),
                    "{class:?} has an empty label"
                );
            }
        }
    }

    #[test]
    fn overlay_catalog_entries_are_not_registry_actions() {
        // Discovery-only: catalog rows never become descriptors, aliases, or
        // palette commands; the registry keeps exactly its own commands.
        for route in OVERLAY_HELP_ROUTES {
            for entry in route.entries() {
                assert!(
                    !ACTION_DESCRIPTORS.iter().any(|descriptor| {
                        (descriptor.label, descriptor.category) == (entry.label, route.title)
                    }),
                    "{:?} row {:?} duplicates a registry descriptor",
                    route.class,
                    entry.label
                );
            }
        }
        let context = ActionContext {
            origin: HelpOrigin::OverlayClass(OverlayHelpClass::TrashBrowser),
            mode: ActionMode::Text,
            overlay_blocks_normal_actions: true,
            ..ActionContext::default()
        };
        let ids: Vec<_> = available_actions(&context)
            .into_iter()
            .map(|action| action.request.id)
            .collect();
        assert_eq!(ids, vec![ActionId::ContextHelp]);
        assert!(overlay_help_for(&context).is_some());
    }

    #[test]
    fn command_aliases_are_unique_and_resolve_by_longest_word_boundary() {
        let mut aliases = BTreeSet::new();
        for descriptor in ACTION_DESCRIPTORS {
            for alias in descriptor.command_aliases {
                assert!(aliases.insert(*alias), "duplicate command alias: {alias}");
                assert_eq!(
                    resolve_command(alias).map(|(found, rest)| (found.id, rest)),
                    Some((descriptor.id, ""))
                );
            }
        }
        assert!(resolve_command("refreshing").is_none());
        assert_eq!(
            resolve_command("rate 7").map(|(descriptor, rest)| (descriptor.id, rest)),
            Some((ActionId::Rate, "7"))
        );
    }

    #[test]
    fn daemon_feature_editability_requires_authoritative_config() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let focused = app.active_tab().focused_pane;
        *app.active_tab_mut()
            .layout
            .find_pane_mut(focused)
            .expect("focused pane") = Pane::Settings;
        app.settings_state.section = SettingsSection::RetriesRecovery;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.selected_index = 0;
        app.poll.connected = true;

        let pending = ActionContext::from_app(&app);
        assert!(!pending.authoritative_config_ready);
        assert!(!pending.settings_row_editable);

        app.poll.authoritative_config_ready = true;
        let ready = ActionContext::from_app(&app);
        assert!(ready.authoritative_config_ready);
        assert!(ready.settings_row_editable);
    }

    #[test]
    fn system_prompt_and_classifier_require_authoritative_config_only() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let focused = app.active_tab().focused_pane;
        *app.active_tab_mut()
            .layout
            .find_pane_mut(focused)
            .expect("focused pane") = Pane::Settings;
        app.settings_state.focus = SettingsFocus::Items;
        app.poll.connected = true;

        app.settings_state.section = SettingsSection::SystemPrompt;
        app.settings_state.selected_index = 0;
        assert!(!ActionContext::from_app(&app).settings_row_editable);

        app.settings_state.section = SettingsSection::ModelRoles;
        app.settings_state.selected_index = 0;
        assert!(ActionContext::from_app(&app).settings_row_editable);
        app.settings_state.selected_index = 5;
        assert!(!ActionContext::from_app(&app).settings_row_editable);

        app.poll.authoritative_config_ready = true;
        app.settings_state.section = SettingsSection::SystemPrompt;
        app.settings_state.selected_index = 0;
        assert!(ActionContext::from_app(&app).settings_row_editable);
        app.settings_state.section = SettingsSection::ModelRoles;
        app.settings_state.selected_index = 5;
        assert!(ActionContext::from_app(&app).settings_row_editable);
    }

    #[test]
    fn t30_descriptor_ids_are_unique_and_context_overloads_are_explicit() {
        let mut ids = BTreeSet::new();
        let mut bindings = BTreeSet::new();
        for descriptor in ACTION_DESCRIPTORS {
            assert!(
                ids.insert(descriptor.id),
                "duplicate action id {:?}",
                descriptor.id
            );
            for binding in descriptor.bindings {
                if !bindings.insert((binding.route, binding.sequence)) {
                    assert!(
                        binding.route == ActionRoute::IssueTracker
                            && matches!(binding.sequence, "S" | "Enter" | "l"),
                        "unexpected context-overloaded binding {:?} {}",
                        binding.route,
                        binding.sequence
                    );
                }
            }
        }
        for (route, sequence, expected) in [
            (ActionRoute::IssueTracker, "S", 2),
            (ActionRoute::IssueTracker, "Enter", 3),
            // #5433: `l` edits labels in the table and moves the board cursor right.
            (ActionRoute::IssueTracker, "l", 2),
        ] {
            assert_eq!(
                ACTION_DESCRIPTORS
                    .iter()
                    .flat_map(|descriptor| descriptor.bindings)
                    .filter(|binding| binding.route == route && binding.sequence == sequence)
                    .count(),
                expected,
                "context overload count changed for {route:?} {sequence}"
            );
        }
    }

    #[test]
    fn available_actions_equal_available_resolver_results() {
        for surface in [
            ActionSurface::SessionList,
            ActionSurface::Settings,
            ActionSurface::IssueTracker,
            ActionSurface::ScheduleBrowser,
            ActionSurface::ThemeRoleEditor,
        ] {
            let context = ActionContext {
                surface,
                has_selection: true,
                connected: true,
                selected_id: Some(Uuid::nil()),
                selected_issue_session_id: Some(Uuid::nil()),
                selected_theme_role: Some(ThemeRole::Accent),
                selected_theme_role_overridden: true,
                ..ActionContext::default()
            };
            for action in available_actions(&context) {
                assert_eq!(
                    availability(action.descriptor, &context),
                    ActionAvailability::Available(action.request)
                );
                assert_eq!(
                    recheck_request(&context, action.request),
                    ActionAvailability::Available(action.request)
                );
            }
        }
    }

    #[test]
    fn contextual_results_follow_selection_pending_and_authority() {
        let mut context = ActionContext {
            surface: ActionSurface::ScheduleBrowser,
            connected: true,
            ..ActionContext::default()
        };
        let empty: BTreeSet<_> = available_actions(&context)
            .into_iter()
            .map(|a| a.request.id)
            .collect();
        assert!(!empty.contains(&ActionId::ScheduleEdit));
        context.has_selection = true;
        context.selected_id = Some(Uuid::nil());
        let selected: BTreeSet<_> = available_actions(&context)
            .into_iter()
            .map(|a| a.request.id)
            .collect();
        assert!(selected.contains(&ActionId::ScheduleEdit));
        assert!(!selected.contains(&ActionId::ScheduleDelete));
        context.mode = ActionMode::PendingDelete;
        let pending: BTreeSet<_> = available_actions(&context)
            .into_iter()
            .map(|a| a.request.id)
            .collect();
        assert!(pending.contains(&ActionId::ScheduleDelete));
        context.connected = false;
        let disconnected: BTreeSet<_> = available_actions(&context)
            .into_iter()
            .map(|a| a.request.id)
            .collect();
        assert!(!disconnected.contains(&ActionId::ScheduleRefresh));
        assert!(!disconnected.contains(&ActionId::ScheduleNew));
        assert!(!disconnected.contains(&ActionId::ScheduleEdit));
        assert!(!disconnected.contains(&ActionId::ScheduleToggle));
        assert!(!disconnected.contains(&ActionId::ScheduleTrigger));
        assert!(!disconnected.contains(&ActionId::ScheduleDelete));

        context.connected = true;
        context.schedule_loading = true;
        let loading: BTreeSet<_> = available_actions(&context)
            .into_iter()
            .map(|a| a.request.id)
            .collect();
        assert!(!loading.contains(&ActionId::MoveDown));
        assert!(!loading.contains(&ActionId::ScheduleNew));
        assert!(!loading.contains(&ActionId::ScheduleEdit));
    }

    #[test]
    fn issue_workspace_registry_bindings_are_unique_context_fenced_and_raw_keyed() {
        let selected_id = Uuid::new_v4();
        let local = ActionContext {
            surface: ActionSurface::IssueTracker,
            issue_tab: Some(crate::types::IssueWorkspaceTab::Local),
            has_selection: true,
            selected_id: Some(selected_id),
            selected_issue_status: Some(ActionIssueStatus::Active),
            selected_issue_archived: Some(false),
            connected: true,
            ..ActionContext::default()
        };
        let text_editor = ActionContext {
            mode: ActionMode::Text,
            ..local
        };
        let stale_editor = ActionContext {
            mode: ActionMode::Text,
            issue_stale_editor: true,
            ..local
        };
        let local_only = [
            ActionId::IssueNew,
            ActionId::IssueEdit,
            ActionId::IssueStatus,
            ActionId::IssuePriority,
            ActionId::IssueAssignee,
            ActionId::IssueLabels,
            ActionId::IssueDependencies,
            ActionId::IssueArmCancel,
            ActionId::IssueYankArm,
            ActionId::IssueCopyUuid,
            ActionId::IssueCopyNumber,
            ActionId::IssueSearch,
            ActionId::IssueGoToNumber,
            ActionId::IssueFilter,
            ActionId::IssueSort,
            ActionId::IssueJumpArm,
            ActionId::IssueJumpStart,
            ActionId::IssueJumpEnd,
        ];
        for id in local_only {
            let descriptor = ACTION_DESCRIPTORS
                .iter()
                .find(|descriptor| descriptor.id == id)
                .unwrap_or_else(|| panic!("missing Issues descriptor {id:?}"));
            assert!(matches!(
                availability(descriptor, &local),
                ActionAvailability::Available(_)
            ));
            assert!(matches!(
                availability(descriptor, &text_editor),
                ActionAvailability::Unavailable { .. }
            ));
            assert_eq!(
                ACTION_DESCRIPTORS
                    .iter()
                    .filter(|candidate| candidate.id == id)
                    .count(),
                1,
                "{id:?} must have exactly one descriptor"
            );
        }

        let raw_cases = [
            (ActionMode::Normal, KeyCode::Char('n'), ActionId::IssueNew),
            (
                ActionMode::Normal,
                KeyCode::Char('d'),
                ActionId::IssueArmCancel,
            ),
            (
                ActionMode::PendingDelete,
                KeyCode::Char('d'),
                ActionId::IssueCancel,
            ),
            (
                ActionMode::PendingYank,
                KeyCode::Char('y'),
                ActionId::IssueCopyUuid,
            ),
            (
                ActionMode::PendingYank,
                KeyCode::Char('#'),
                ActionId::IssueCopyNumber,
            ),
            (
                ActionMode::Normal,
                KeyCode::Char('#'),
                ActionId::IssueGoToNumber,
            ),
            (
                ActionMode::PendingJump,
                KeyCode::Char('g'),
                ActionId::IssueJumpStart,
            ),
            (
                ActionMode::Normal,
                KeyCode::Char('G'),
                ActionId::IssueJumpEnd,
            ),
        ];
        for (mode, key, expected) in raw_cases {
            let context = ActionContext { mode, ..local };
            assert_eq!(
                request_for_key(&context, KeyEvent::new(key, KeyModifiers::NONE)),
                ActionAvailability::Available(materialize(&context, expected))
            );
        }
        assert_eq!(
            request_for_key(
                &local,
                KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT)
            ),
            ActionAvailability::Available(materialize(&local, ActionId::IssueStatus))
        );
        for (key, expected) in [
            (KeyCode::Char('l'), ActionId::IssueReloadLatest),
            (KeyCode::Char('r'), ActionId::IssueRebaseDraft),
        ] {
            let request = materialize(&stale_editor, expected);
            assert_eq!(
                request_for_key(&stale_editor, KeyEvent::new(key, KeyModifiers::CONTROL)),
                ActionAvailability::Available(request)
            );
            assert!(
                available_actions(&stale_editor)
                    .iter()
                    .any(|action| action.request == request)
            );
            assert_eq!(
                ACTION_DESCRIPTORS
                    .iter()
                    .filter(|descriptor| descriptor.id == expected)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn issue_workspace_mutation_eligibility_and_confirmation_routes_are_exact() {
        let selected_id = Uuid::new_v4();
        let base = ActionContext {
            surface: ActionSurface::IssueTracker,
            issue_tab: Some(crate::types::IssueWorkspaceTab::Local),
            has_selection: true,
            selected_id: Some(selected_id),
            connected: true,
            ..ActionContext::default()
        };
        let guarded = [
            ActionId::IssueEdit,
            ActionId::IssueStatus,
            ActionId::IssueReopen,
            ActionId::IssuePriority,
            ActionId::IssueAssignee,
            ActionId::IssueLabels,
            ActionId::IssueDependencies,
            ActionId::IssueArmCancel,
            ActionId::IssueCancel,
            ActionId::IssueArchive,
            ActionId::IssueConfirmArchive,
            ActionId::IssueRestore,
        ];
        let cases = [
            (
                "active",
                ActionContext {
                    selected_issue_status: Some(ActionIssueStatus::Active),
                    selected_issue_archived: Some(false),
                    ..base
                },
                &[
                    ActionId::IssueEdit,
                    ActionId::IssueStatus,
                    ActionId::IssuePriority,
                    ActionId::IssueAssignee,
                    ActionId::IssueLabels,
                    ActionId::IssueDependencies,
                    ActionId::IssueArmCancel,
                ][..],
            ),
            (
                "terminal",
                ActionContext {
                    selected_issue_status: Some(ActionIssueStatus::Terminal),
                    selected_issue_archived: Some(false),
                    ..base
                },
                &[
                    ActionId::IssueReopen,
                    ActionId::IssueDependencies,
                    ActionId::IssueArchive,
                ][..],
            ),
            (
                "archived terminal",
                ActionContext {
                    selected_issue_status: Some(ActionIssueStatus::Terminal),
                    selected_issue_archived: Some(true),
                    ..base
                },
                &[ActionId::IssueDependencies, ActionId::IssueRestore][..],
            ),
            (
                "pending cancellation",
                ActionContext {
                    mode: ActionMode::PendingDelete,
                    selected_issue_status: Some(ActionIssueStatus::Active),
                    selected_issue_archived: Some(false),
                    ..base
                },
                &[ActionId::IssueCancel][..],
            ),
            (
                "pending archive",
                ActionContext {
                    mode: ActionMode::PendingArchive,
                    selected_issue_status: Some(ActionIssueStatus::Terminal),
                    selected_issue_archived: Some(false),
                    ..base
                },
                &[ActionId::IssueConfirmArchive][..],
            ),
        ];
        for (name, context, expected) in cases {
            for id in guarded {
                let descriptor = ACTION_DESCRIPTORS
                    .iter()
                    .find(|descriptor| descriptor.id == id)
                    .unwrap_or_else(|| panic!("missing descriptor {id:?}"));
                assert_eq!(
                    matches!(
                        availability(descriptor, &context),
                        ActionAvailability::Available(_)
                    ),
                    expected.contains(&id),
                    "{name} eligibility mismatch for {id:?}"
                );
            }
        }

        let terminal = cases[1].1;
        assert_eq!(
            request_for_key(
                &terminal,
                KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT)
            ),
            ActionAvailability::Available(materialize(&terminal, ActionId::IssueReopen))
        );
        let archived = cases[2].1;
        assert_eq!(
            request_for_key(
                &archived,
                KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)
            ),
            ActionAvailability::Available(materialize(&archived, ActionId::IssueDependencies))
        );
        assert_eq!(
            request_for_key(
                &archived,
                KeyEvent::new(KeyCode::Char('U'), KeyModifiers::SHIFT)
            ),
            ActionAvailability::Available(materialize(&archived, ActionId::IssueRestore))
        );
        let pending_archive = cases[4].1;
        assert_eq!(
            request_for_key(
                &pending_archive,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
            ),
            ActionAvailability::Available(materialize(
                &pending_archive,
                ActionId::IssueConfirmArchive
            ))
        );
        let help = available_actions(&pending_archive);
        assert!(help.iter().any(|action| {
            action.request.id == ActionId::IssueConfirmArchive
                && action.descriptor.label == "Confirm archive"
        }));

        let loading_archived = ActionContext {
            issue_loading: true,
            ..archived
        };
        let dependency = ACTION_DESCRIPTORS
            .iter()
            .find(|descriptor| descriptor.id == ActionId::IssueDependencies)
            .expect("dependency descriptor");
        assert!(matches!(
            availability(dependency, &loading_archived),
            ActionAvailability::Unavailable { .. }
        ));
    }

    #[test]
    fn issue_form_inspector_and_retry_help_match_raw_routes() {
        let form = ActionContext {
            surface: ActionSurface::IssueTracker,
            issue_tab: Some(crate::types::IssueWorkspaceTab::Local),
            mode: ActionMode::Text,
            issue_form_selectable: true,
            connected: true,
            ..ActionContext::default()
        };
        assert_eq!(
            request_for_key(&form, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ActionAvailability::Available(ActionRequest::plain(ActionId::IssueSelectFormValue))
        );

        let retry = ActionContext {
            mode: ActionMode::Normal,
            issue_retry_pending: true,
            ..form
        };
        assert_eq!(
            request_for_key(&retry, KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            ActionAvailability::Available(ActionRequest::plain(ActionId::IssueRetryMutation))
        );

        let inspector = ActionContext {
            mode: ActionMode::Normal,
            has_selection: true,
            issue_retry_pending: false,
            issue_inspector: true,
            ..form
        };
        for (key, expected) in [
            (KeyCode::Tab, ActionId::IssueInspectorNextSection),
            (KeyCode::PageUp, ActionId::IssueInspectorPreviousPage),
            (KeyCode::PageDown, ActionId::IssueInspectorNextPage),
        ] {
            assert_eq!(
                request_for_key(&inspector, KeyEvent::new(key, KeyModifiers::NONE)),
                ActionAvailability::Available(ActionRequest::plain(expected))
            );
        }
    }

    #[test]
    fn session_text_modes_own_keys_instead_of_advertising_normal_actions() {
        let normal = ActionContext {
            surface: ActionSurface::SessionList,
            mode: ActionMode::Normal,
            has_selection: true,
            ..ActionContext::default()
        };
        assert!(!available_actions(&normal).is_empty());

        for mode in [ActionMode::Search, ActionMode::Text] {
            let context = ActionContext { mode, ..normal };
            let help_actions = available_actions(&context);
            assert_eq!(help_actions.len(), 1);
            assert_eq!(help_actions[0].request.id, ActionId::ContextHelp);
            assert_eq!(
                bindings_for_action(&help_actions[0], &context),
                ["Ctrl-Alt-G"]
            );
            assert!(matches!(
                request_for_key(
                    &context,
                    KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE)
                ),
                ActionAvailability::Unavailable { .. }
            ));
            assert!(!has_binding_for_key(
                &context,
                KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE)
            ));
            assert!(has_binding_for_key(
                &context,
                KeyEvent::new(
                    KeyCode::Char('g'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT
                )
            ));
        }
    }

    #[test]
    fn target_context_matrix_changes_help_and_preserves_dispatch_equality() {
        let base = ActionContext {
            surface: ActionSurface::SessionList,
            has_selection: true,
            selected_session_leaf: true,
            selected_session_status: Some(rsi_common::types::SessionStatus::Running),
            connected: true,
            operator: true,
            ..ActionContext::default()
        };
        let contexts = [
            base,
            ActionContext {
                has_selection: false,
                ..base
            },
            ActionContext {
                selected_session_leaf: false,
                selected_session_container: true,
                ..base
            },
            ActionContext {
                selected_session_status: Some(rsi_common::types::SessionStatus::Archived),
                ..base
            },
            ActionContext {
                operator: false,
                ..base
            },
            ActionContext {
                connected: false,
                ..base
            },
            ActionContext {
                hierarchy_descended: true,
                ..base
            },
            ActionContext {
                mode: ActionMode::Search,
                ..base
            },
        ];
        let baseline: BTreeSet<_> = available_actions(&base)
            .into_iter()
            .map(|action| action.request.id)
            .collect();
        for context in contexts {
            let ids: BTreeSet<_> = available_actions(&context)
                .into_iter()
                .map(|action| action.request.id)
                .collect();
            for request in available_actions(&context) {
                assert_eq!(
                    recheck_request(&context, request.request),
                    ActionAvailability::Available(request.request),
                    "{:?} must dispatch exactly as help advertises",
                    request.request.id
                );
            }
            if context != base {
                assert_ne!(ids, baseline, "context transition must change help");
            }
        }
    }

    #[test]
    fn session_detail_lifecycle_actions_require_empty_input_and_use_list_selection() {
        use crate::app::app_test_helpers::with_session_list;
        use crate::types::PopupMode;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use rsi_common::types::SessionStatus;

        let mut app = with_session_list(2);
        app.poll.connected = true;
        let displayed_id = app.filtered_session_order[0];
        let selected_id = app.filtered_session_order[1];
        app.sessions.get_mut(&displayed_id).unwrap().session.status = SessionStatus::Completed;
        app.sessions.get_mut(&selected_id).unwrap().session.status = SessionStatus::Running;
        app.enter_session();
        if let crate::types::Pane::SessionList {
            selected_index,
            selected_session,
            ..
        } = app.session_list_pane_mut()
        {
            *selected_index = 1;
            *selected_session = Some(selected_id);
        }

        let context = ActionContext::from_app(&app);
        assert_eq!(context.origin, HelpOrigin::SessionDetail);
        assert!(context.session_detail_actions_available);
        assert_eq!(context.selected_id, Some(selected_id));
        assert_eq!(
            context.selected_session_status,
            Some(SessionStatus::Running)
        );
        for (key, expected) in [
            (KeyCode::Enter, ActionId::Open),
            (KeyCode::Char('x'), ActionId::InterruptSession),
            (KeyCode::Char('X'), ActionId::HardInterruptSession),
        ] {
            assert!(matches!(
                request_for_key(&context, KeyEvent::new(key, KeyModifiers::NONE)),
                ActionAvailability::Available(request) if request.id == expected
            ));
        }
        let continue_descriptor = ACTION_DESCRIPTORS
            .iter()
            .find(|descriptor| descriptor.id == ActionId::ContinueSession)
            .expect("continue descriptor");
        assert!(matches!(
            availability(continue_descriptor, &context),
            ActionAvailability::Available(request) if request.id == ActionId::ContinueSession
        ));

        let detail_state = app.sessions.get_mut(&displayed_id).unwrap();
        detail_state.input_bar.surface =
            crate::input_surface::InputSurface::new_insert_with_content(vec!["draft".into()]);
        detail_state.input_bar.surface.mode = PopupMode::Normal;
        let draft_context = ActionContext::from_app(&app);
        assert!(!draft_context.session_detail_actions_available);
        for key in [KeyCode::Enter, KeyCode::Char('x'), KeyCode::Char('X')] {
            assert!(matches!(
                request_for_key(&draft_context, KeyEvent::new(key, KeyModifiers::NONE)),
                ActionAvailability::Unavailable { .. }
            ));
        }
    }

    #[test]
    fn t31_list_and_detail_proxy_help_expose_copy_uuid_with_yy_and_recheck() {
        use crate::app::app_test_helpers::with_session_list;

        let mut app = with_session_list(1);
        app.enter_session();
        app.detail_list_focused = true;
        let proxy = ActionContext::from_app(&app);
        assert_eq!(proxy.physical_pane, ActionPane::SessionDetail);
        assert_eq!(proxy.interaction_pane, ActionPane::SessionList);
        assert_eq!(proxy.surface, ActionSurface::SessionList);
        let copy = available_actions(&proxy)
            .into_iter()
            .find(|action| action.request.id == ActionId::CopySessionUuid)
            .expect("detail-list proxy must expose Copy Session UUID");
        assert_eq!(
            binding_sequence(copy.request.id, ActionRoute::Normal),
            Some("yy")
        );
        assert_eq!(
            recheck_request(&proxy, copy.request),
            ActionAvailability::Available(copy.request)
        );

        let focused = app.active_tab().focused_pane;
        *app.active_tab_mut()
            .layout
            .find_pane_mut(focused)
            .expect("focused pane") = Pane::Settings;
        app.detail_list_focused = false;
        app.settings_state.focus = SettingsFocus::Categories;
        let categories = ActionContext::from_app(&app);
        let category_ids: BTreeSet<_> = available_actions(&categories)
            .into_iter()
            .map(|action| action.request.id)
            .collect();
        app.settings_state.focus = SettingsFocus::Items;
        let items = ActionContext::from_app(&app);
        let item_ids: BTreeSet<_> = available_actions(&items)
            .into_iter()
            .map(|action| action.request.id)
            .collect();
        assert!(category_ids.contains(&ActionId::NavigateForward));
        assert!(!category_ids.contains(&ActionId::NavigateBack));
        assert!(item_ids.contains(&ActionId::NavigateBack));
        assert_ne!(category_ids, item_ids);

        let pane_id = app.active_tab().focused_pane;
        *app.active_tab_mut()
            .layout
            .find_pane_mut(pane_id)
            .expect("focused pane") =
            Pane::Issues(crate::types::IssueWorkspaceState::new(Some(Uuid::new_v4())));
        let empty_issue = ActionContext::from_app(&app);
        assert!(
            !available_actions(&empty_issue)
                .iter()
                .any(|action| action.request.id == ActionId::IssueOpenSession)
        );
    }

    #[test]
    fn context_captures_tab_zone_hierarchy_session_and_authority_facts() {
        use crate::app::app_test_helpers::with_session_list;
        use chrono::Utc;

        let mut app = with_session_list(2);
        let selected_id = app.selected_session_id().expect("selected session");
        let other_id = app
            .filtered_session_order
            .iter()
            .copied()
            .find(|id| *id != selected_id)
            .expect("second session");
        let project_id = Uuid::new_v4();
        app.active_tab_mut().project_id = Some(project_id);
        app.active_tab_mut().descent_path = vec![Uuid::new_v4()];
        if let Some(Pane::SessionList { active_zone, .. }) = app.focused_pane_mut() {
            *active_zone = SessionListZone::Jobs;
        }
        if let Some(state) = app.sessions.get_mut(&selected_id) {
            state.session.session_kind = rsi_common::types::SessionKind::Epic;
            state.session.status = rsi_common::types::SessionStatus::WaitingApproval;
            state.session.pinned_at = Some(Utc::now());
            state.session.lead_session_id = Some(other_id);
        }
        if let Some(state) = app.sessions.get_mut(&other_id) {
            state.session.session_kind = rsi_common::types::SessionKind::Group;
            state.session.lead_session_id = Some(selected_id);
        }
        app.poll.connected = true;
        app.poll.batch_fetch_supported = false;
        app.poll.push_supported = true;
        app.poll.memory_search_supported = true;
        app.poll.sandbox_supported = true;

        let context = ActionContext::from_app(&app);
        assert_eq!(context.active_tab_index, 0);
        assert_eq!(context.project_id, Some(project_id));
        assert_eq!(context.session_list_zone, Some(SessionListZone::Jobs));
        assert!(context.hierarchy_descended);
        assert_eq!(context.focus, ActionFocus::SessionList);
        assert_eq!(context.selection_kind, ActionSelectionKind::Session);
        assert_eq!(
            context.selected_session_kind,
            Some(rsi_common::types::SessionKind::Epic)
        );
        assert_eq!(
            context.selected_session_status,
            Some(rsi_common::types::SessionStatus::WaitingApproval)
        );
        assert!(context.selected_session_pinned);
        assert!(context.selected_session_container);
        assert!(!context.selected_session_leaf);
        assert!(context.selected_session_has_lead);
        assert!(context.operator);
        assert!(context.connected);
        assert!(!context.batch_fetch_supported);
        assert!(context.push_supported);
        assert!(context.memory_search_supported);
        assert!(context.sandbox_supported);
    }

    #[test]
    fn target_context_matrix_tracks_object_loading_pending_and_text_modes() {
        use crate::app::app_test_helpers::with_session_list;
        use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};

        let mut app = with_session_list(0);
        let pane_id = app.active_tab().focused_pane;
        let mut state = crate::types::IssueWorkspaceState::new(Some(Uuid::new_v4()));
        state.local.selected_issue_id = Some(Uuid::new_v4());
        state
            .data_state_mut(crate::types::IssueWorkspaceDataKind::LocalPage)
            .load_state = crate::types::IssueWorkspaceLoadState::Fresh;
        *app.active_tab_mut()
            .layout
            .find_pane_mut(pane_id)
            .expect("focused pane") = Pane::Issues(state);
        let issue = ActionContext::from_app(&app);
        assert_eq!(issue.focus, ActionFocus::IssueList);
        assert_eq!(issue.selection_kind, ActionSelectionKind::Issue);
        assert!(!issue.issue_loading);

        let now = chrono::Utc::now();
        let job_id = Uuid::new_v4();
        app.overlay = OverlayState::ScheduleBrowser {
            jobs: vec![ScheduledJob {
                id: job_id,
                name: "nightly".to_string(),
                message: "run".to_string(),
                schedule: ScheduleSpec {
                    recurrence: Recurrence::Once,
                    anchor: now,
                },
                last_fired_at: None,
                next_fire_at: now,
                enabled: false,
                working_dir: None,
                provider: None,
                model: None,
                project_id: None,
                created_at: now,
                updated_at: now,
                wake_mode: WakeMode::Fresh,
                wake_session_id: None,
            }],
            selected_index: 0,
            loading: false,
            pending_delete: true,
            paging: Default::default(),
        };
        let schedule = ActionContext::from_app(&app);
        assert_eq!(schedule.focus, ActionFocus::ScheduleList);
        assert_eq!(schedule.selection_kind, ActionSelectionKind::ScheduledJob);
        assert_eq!(schedule.selected_id, Some(job_id));
        assert_eq!(schedule.selected_schedule_enabled, Some(false));
        assert_eq!(schedule.mode, ActionMode::PendingDelete);
        assert!(!schedule.schedule_loading);

        app.push_current_overlay();
        app.overlay = OverlayState::KeybindingsHelp {
            view: crate::overlay::keybindings_help::HelpView::Contextual,
            scroll_offset: 0,
            filter: "delete".to_string(),
            search_active: true,
            origin: HelpOrigin::ScheduleBrowser,
        };
        let help = ActionContext::from_app(&app);
        assert_eq!(help.surface, ActionSurface::ScheduleBrowser);
        assert!(help.help_search_active);
        assert_eq!(help.mode, ActionMode::PendingDelete);
        assert_eq!(help.selected_id, Some(job_id));

        app.overlay_stack.clear();
        app.overlay = OverlayState::ThemeRoleEditor {
            role: ThemeRole::Accent,
            input: "#010203".to_string(),
            opening_overrides: Vec::new(),
            assessment: None,
            committed: false,
            pending_acknowledgement: None,
        };
        let editing = ActionContext::from_app(&app);
        assert_eq!(editing.focus, ActionFocus::ThemeRoleInput);
        assert_eq!(editing.mode, ActionMode::RoleEdit);
        assert!(editing.role_editor_text_entry);

        if let OverlayState::ThemeRoleEditor { committed, .. } = &mut app.overlay {
            *committed = true;
        }
        let committed = ActionContext::from_app(&app);
        assert_eq!(committed.focus, ActionFocus::ThemeRoleCommitted);
        assert_eq!(committed.mode, ActionMode::Normal);
        assert!(!committed.role_editor_text_entry);
    }

    #[test]
    fn settings_empty_and_read_only_rows_omit_no_op_actions() {
        use crate::app::app_test_helpers::with_session_list;

        let mut app = with_session_list(0);
        let focused = app.active_tab().focused_pane;
        *app.active_tab_mut()
            .layout
            .find_pane_mut(focused)
            .expect("focused pane") = Pane::Settings;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.selected_index = 0;

        let ids_for = |app: &App| {
            available_actions(&ActionContext::from_app(app))
                .into_iter()
                .map(|action| action.request.id)
                .collect::<BTreeSet<_>>()
        };

        app.settings_state.section = SettingsSection::ClaudeSkills;
        app.cached_user_skills = Some(Vec::new());
        let skills = ids_for(&app);
        for id in [
            ActionId::Open,
            ActionId::ToggleSetting,
            ActionId::SettingsDelete,
            ActionId::SettingsEnable,
        ] {
            assert!(!skills.contains(&id), "empty skills advertised {id:?}");
        }

        app.settings_state.section = SettingsSection::RetriesRecovery;
        app.daemon_features.clear();
        let daemon = ids_for(&app);
        assert!(!daemon.contains(&ActionId::Open));
        assert!(!daemon.contains(&ActionId::ToggleSetting));

        app.settings_state.section = SettingsSection::Usage;
        let stats = ids_for(&app);
        assert!(!stats.contains(&ActionId::Open));
        assert!(!stats.contains(&ActionId::ToggleSetting));

        app.settings_state.section = SettingsSection::ApiProviders;
        app.settings.custom_providers.clear();
        let providers = ids_for(&app);
        assert!(providers.contains(&ActionId::Open));
        assert!(providers.contains(&ActionId::ToggleSetting));
        assert!(providers.contains(&ActionId::SettingsAdd));
        assert!(!providers.contains(&ActionId::SettingsDelete));

        app.settings_state.section = SettingsSection::ClaudeHooks;
        app.cached_hook_rows.clear();
        let hooks = ids_for(&app);
        assert!(hooks.contains(&ActionId::Open));
        assert!(hooks.contains(&ActionId::ToggleSetting));
        assert!(hooks.contains(&ActionId::SettingsAdd));
        assert!(!hooks.contains(&ActionId::SettingsDelete));

        app.settings_state.section = SettingsSection::Budgets;
        app.cached_model_control_status = None;
        let budgets = ids_for(&app);
        assert!(budgets.contains(&ActionId::Open));
        assert!(budgets.contains(&ActionId::ToggleSetting));
        assert!(budgets.contains(&ActionId::SettingsAdd));
        assert!(!budgets.contains(&ActionId::SettingsDelete));
    }

    /// #7516: a discovered project MCP server is a row the row actions target,
    /// after the operator's own servers.
    #[test]
    fn discovered_project_mcp_rows_exist_for_the_row_actions() {
        let mut app = crate::mcp_server_rows::fixtures::app_with_one_server_and_two_discovered();
        app.settings_state.section = SettingsSection::McpServers;
        for index in 0..3 {
            app.settings_state.selected_index = index;
            let facts = settings_row_facts(&app);
            assert!(facts.exists, "row {index}");
            assert!(facts.enableable, "row {index}");
            assert!(facts.editable, "row {index}");
            assert!(!facts.placeholder, "row {index}");
        }
        app.settings_state.selected_index = 3;
        assert!(!settings_row_facts(&app).exists);

        // Only discovered servers: the first row is one of them, no placeholder.
        app.cached_mcp_servers = Some(rsi_common::mcp::ListMcpServersResult {
            servers: Vec::new(),
        });
        app.settings_state.selected_index = 0;
        let facts = settings_row_facts(&app);
        assert!(facts.exists);
        assert!(!facts.placeholder);
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn role_editor_help_matches_text_ownership_state() {
        let text_context = ActionContext {
            surface: ActionSurface::ThemeRoleEditor,
            mode: ActionMode::RoleEdit,
            role_editor_text_entry: true,
            selected_theme_role: Some(ThemeRole::Accent),
            ..ActionContext::default()
        };
        let text_help = available_actions(&text_context);
        let help_action = text_help
            .iter()
            .find(|action| action.request.id == ActionId::ContextHelp)
            .expect("text-entry help remains discoverable");
        assert_eq!(
            bindings_for_action(help_action, &text_context),
            ["Ctrl-Alt-G"]
        );
        assert_eq!(
            request_for_key(
                &text_context,
                KeyEvent::new(
                    KeyCode::Char('g'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT
                )
            ),
            ActionAvailability::Available(ActionRequest::plain(ActionId::ContextHelp))
        );
        assert!(matches!(
            request_for_key(
                &text_context,
                KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE)
            ),
            ActionAvailability::Unavailable { .. }
        ));

        let committed_context = ActionContext {
            role_editor_text_entry: false,
            mode: ActionMode::Normal,
            ..text_context
        };
        let help_request = ActionRequest::plain(ActionId::ContextHelp);
        assert_eq!(
            request_for_key(
                &committed_context,
                KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE)
            ),
            ActionAvailability::Available(help_request)
        );
        assert!(
            available_actions(&committed_context)
                .iter()
                .any(|action| action.request == help_request)
        );
    }

    #[test]
    fn session_mutations_advertise_only_their_executor_domains() {
        use rsi_common::types::SessionStatus;

        let session_ids = |context: ActionContext| {
            available_actions(&context)
                .into_iter()
                .map(|action| action.request.id)
                .filter(|id| {
                    matches!(
                        id,
                        ActionId::InterruptSession
                            | ActionId::ContinueSession
                            | ActionId::TogglePin
                            | ActionId::ArchiveSession
                            | ActionId::UnarchiveSession
                    )
                })
                .collect::<BTreeSet<_>>()
        };
        let context = |status, leaf, zone| ActionContext {
            surface: ActionSurface::SessionList,
            mode: ActionMode::Normal,
            connected: true,
            operator: true,
            has_selection: true,
            selected_session_leaf: leaf,
            selected_session_status: Some(status),
            session_list_zone: Some(zone),
            ..ActionContext::default()
        };

        assert_eq!(
            session_ids(context(SessionStatus::Running, true, SessionListZone::Main)),
            BTreeSet::from([
                ActionId::InterruptSession,
                ActionId::ContinueSession,
                ActionId::TogglePin,
                ActionId::ArchiveSession,
            ])
        );
        assert_eq!(
            session_ids(context(
                SessionStatus::Starting,
                true,
                SessionListZone::Main
            )),
            BTreeSet::from([
                ActionId::InterruptSession,
                ActionId::TogglePin,
                ActionId::ArchiveSession,
            ])
        );
        assert_eq!(
            session_ids(context(
                SessionStatus::Completed,
                true,
                SessionListZone::Main
            )),
            BTreeSet::from([
                ActionId::ContinueSession,
                ActionId::TogglePin,
                ActionId::ArchiveSession,
            ])
        );
        assert_eq!(
            session_ids(context(
                SessionStatus::Archived,
                true,
                SessionListZone::Archive
            )),
            BTreeSet::from([ActionId::TogglePin, ActionId::UnarchiveSession,])
        );
        assert_eq!(
            session_ids(context(
                SessionStatus::Running,
                false,
                SessionListZone::Main
            )),
            BTreeSet::from([ActionId::TogglePin, ActionId::ArchiveSession])
        );

        let mut disconnected = context(SessionStatus::Running, true, SessionListZone::Main);
        disconnected.connected = false;
        assert!(session_ids(disconnected).is_empty());
        let mut non_operator = context(SessionStatus::Running, true, SessionListZone::Main);
        non_operator.operator = false;
        assert!(session_ids(non_operator).is_empty());
    }

    /// T4: every descriptor has an operator summary and a manual chapter.
    #[test]
    fn every_descriptor_has_summary_and_chapter() {
        for descriptor in ACTION_DESCRIPTORS {
            assert!(
                !descriptor.summary.trim().is_empty(),
                "{:?} has a summary",
                descriptor.id
            );
            assert!(
                crate::manual::model::chapter_for_category(descriptor.category).is_some(),
                "{:?} category {} has a manual chapter",
                descriptor.id,
                descriptor.category
            );
        }
    }

    /// T7: no two descriptors claim one Normal `(route, sequence)`, and no
    /// Normal binding is shadowed by a shorter binding that completes first
    /// (the failure that made the old `rc` / `rm` chords unreachable).
    /// Context-dependent duplicates on other routes are listed explicitly.
    #[test]
    fn normal_sequences_do_not_collide() {
        use std::collections::BTreeMap;

        let mut claims: BTreeMap<(ActionRoute, &str), Vec<ActionId>> = BTreeMap::new();
        for descriptor in ACTION_DESCRIPTORS {
            for binding in descriptor.bindings {
                claims
                    .entry((binding.route, binding.sequence))
                    .or_default()
                    .push(descriptor.id);
            }
        }
        let shared: BTreeMap<(ActionRoute, &str), Vec<ActionId>> = claims
            .iter()
            .filter(|(_, ids)| ids.len() > 1)
            .map(|(key, ids)| (*key, ids.clone()))
            .collect();
        assert_eq!(
            shared,
            BTreeMap::from([
                (
                    (ActionRoute::IssueTracker, "Enter"),
                    vec![
                        ActionId::IssueOpenSession,
                        ActionId::IssueSelectFormValue,
                        ActionId::IssueConfirmArchive,
                    ],
                ),
                (
                    (ActionRoute::IssueTracker, "S"),
                    vec![ActionId::IssueStatus, ActionId::IssueReopen],
                ),
                // #5433: labels in the table, column right on the board.
                (
                    (ActionRoute::IssueTracker, "l"),
                    vec![ActionId::IssueLabels, ActionId::IssueBoardColumnRight],
                ),
            ])
        );

        // Key-level tokens: `<Space>` and named keys are one key each.
        fn keys(sequence: &str) -> Vec<String> {
            if matches!(
                sequence,
                "Enter" | "Backspace" | "F2" | "F3" | "Ctrl-M" | "Ctrl-N" | "Ctrl-Alt-G"
            ) {
                return vec![sequence.to_string()];
            }
            let mut rest = sequence;
            let mut keys = Vec::new();
            while let Some(first) = rest.chars().next() {
                if let Some(tail) = rest.strip_prefix("<Space>") {
                    keys.push("<Space>".to_string());
                    rest = tail;
                } else {
                    keys.push(first.to_string());
                    rest = &rest[first.len_utf8()..];
                }
            }
            keys
        }
        let normal: Vec<&str> = claims
            .keys()
            .filter(|(route, _)| *route == ActionRoute::Normal)
            .map(|(_, sequence)| *sequence)
            .collect();
        let reserved_prefixes: BTreeSet<&str> = NORMAL_KEY_RESERVATIONS
            .iter()
            .filter(|reservation| reservation.kind == NormalReservationKind::Prefix)
            .map(|reservation| reservation.sequence)
            .collect();
        let shadowed: Vec<(&str, &str)> = normal
            .iter()
            .flat_map(|short| {
                normal
                    .iter()
                    .filter(move |long| {
                        let (short_keys, long_keys) = (keys(short), keys(long));
                        long_keys.len() > short_keys.len() && long_keys.starts_with(&short_keys)
                    })
                    .map(move |long| (*short, *long))
            })
            .filter(|(short, _)| !reserved_prefixes.contains(short))
            .collect();
        assert_eq!(shadowed, Vec::<(&str, &str)>::new());
    }

    #[test]
    fn descriptor_order_is_stable_for_representative_context() {
        let context = ActionContext {
            surface: ActionSurface::SessionList,
            has_selection: true,
            ..ActionContext::default()
        };
        let ids: Vec<_> = available_actions(&context)
            .into_iter()
            .map(|action| action.request.id)
            .collect();
        assert_eq!(
            ids,
            vec![
                ActionId::ContextHelp,
                ActionId::MoveDown,
                ActionId::MoveUp,
                ActionId::JumpTop,
                ActionId::JumpBottom,
                ActionId::Open,
                ActionId::Search,
                ActionId::Refresh,
                ActionId::OpenThemePicker,
                ActionId::OpenIssuesWorkspace,
                ActionId::DeleteSession,
                ActionId::RotateSession,
                ActionId::Archives,
                ActionId::Alerts,
                ActionId::Quit,
                ActionId::Projects,
                ActionId::Blank,
                ActionId::SettingsCommand,
                ActionId::StopAll,
                ActionId::ClosePane,
                ActionId::TabNext,
                ActionId::TabPrev,
                ActionId::SearchNext,
                ActionId::SearchPrev,
                ActionId::NextAttention,
                ActionId::PrevAttention,
                ActionId::JumpAttention,
                ActionId::NextLabelGroup,
                ActionId::PrevLabelGroup,
                ActionId::GoToMainZone,
                ActionId::GoToJobsZone,
                ActionId::RecentCompletions,
                ActionId::NavigateRight,
                ActionId::AscendOrBack,
                ActionId::SortPicker,
                ActionId::Trash,
                ActionId::EnterInputInsert,
                ActionId::EnterSessionNormal,
                ActionId::PromptPreview,
                ActionId::NextUserMessage,
                ActionId::PrevUserMessage,
                ActionId::OpenFold,
                ActionId::CloseFold,
                ActionId::ToggleFold,
                ActionId::CloseAllFolds,
                ActionId::OpenAllFolds,
                ActionId::ToggleSystemEvents,
                ActionId::ToggleThinkingEvents,
                ActionId::ToggleDaemonNotices,
                ActionId::SessionInfo,
                ActionId::RenameSession,
                ActionId::ModelDropdown,
                ActionId::SwitchSessionModel,
                ActionId::SandboxDiff,
                ActionId::ReassignProject,
                ActionId::ToggleRotation,
                ActionId::TodoPanel,
                ActionId::TodoNext,
                ActionId::TodoPrev,
                ActionId::TodoOpenLink,
                ActionId::TodoDone,
                ActionId::TodoDismiss,
                ActionId::TodoCopy,
                ActionId::TodoRun,
                ActionId::TodoCopyAll,
                ActionId::TodoPopup,
                ActionId::TodoUndo,
                ActionId::TodoAcknowledge,
                ActionId::CommitAndPush,
                ActionId::OpenSessionInNewTab,
                ActionId::GitPanel,
                ActionId::Btop,
                ActionId::FileExplorer,
                ActionId::Telescope,
                ActionId::PromptCreator,
                ActionId::CommandPalette,
                ActionId::QuestionModal,
                ActionId::ScheduleBrowserOpen,
                ActionId::CreateGroup,
                ActionId::CreateEpic,
            ]
        );
    }

    #[test]
    fn recent_file_navigation_stays_bound_while_help_shows_file_explorer() {
        let recent = ACTION_DESCRIPTORS
            .iter()
            .find(|descriptor| descriptor.id == ActionId::OpenRecentFile)
            .expect("recent file action remains registered for navigation");
        assert_eq!(recent.bindings.len(), 9);
        assert!(!recent.show_in_help);

        let context = ActionContext {
            surface: ActionSurface::SessionList,
            has_selection: true,
            ..ActionContext::default()
        };
        let sections = all_commands_sections(&context);
        let rows: Vec<&str> = sections
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(String::as_str))
            .collect();
        assert!(rows.iter().any(|row| row.contains("File explorer")));
        assert!(rows.iter().all(|row| !row.contains("Open recent file N")));
    }

    #[test]
    fn lc_action_and_aliases_share_action_identity() {
        assert_eq!(
            request_from_lc_action(&LcAction::ToggleKeybindingsHelp),
            Some(ActionRequest::plain(ActionId::ContextHelp))
        );
        assert_eq!(
            request_for_alias("help"),
            Some(ActionRequest::plain(ActionId::ContextHelp))
        );
        assert_eq!(
            request_for_alias("refresh"),
            Some(ActionRequest::plain(ActionId::Refresh))
        );
        assert_eq!(
            request_from_lc_action(&LcAction::OpenThemePicker),
            Some(ActionRequest::plain(ActionId::OpenThemePicker))
        );
        assert_eq!(
            request_from_lc_action(&LcAction::OpenIssuesWorkspace),
            Some(ActionRequest::plain(ActionId::OpenIssuesWorkspace))
        );
        assert_eq!(
            request_for_alias("issues"),
            Some(ActionRequest::plain(ActionId::OpenIssuesWorkspace))
        );
    }

    /// Exhaustive, wildcard-free `OverlayState` variant name (T11f): a new
    /// variant fails to compile here until it is named, then fails
    /// `overlay_state_fixtures_cover_every_variant` until it has a fixture.
    fn variant_name(overlay: &OverlayState) -> &'static str {
        match overlay {
            OverlayState::None => "None",
            OverlayState::CommandPalette { .. } => "CommandPalette",
            OverlayState::HarnessManagerScope(..) => "HarnessManagerScope",
            OverlayState::HarnessManagerV2(..) => "HarnessManagerV2",
            OverlayState::ThemePicker { .. } => "ThemePicker",
            OverlayState::ThemeRoleEditor { .. } => "ThemeRoleEditor",
            OverlayState::TextAreaBgEditor { .. } => "TextAreaBgEditor",
            OverlayState::DaemonTextEditor { .. } => "DaemonTextEditor",
            OverlayState::Prompt { .. } => "Prompt",
            OverlayState::ProjectPicker { .. } => "ProjectPicker",
            OverlayState::KeybindingsHelp { .. } => "KeybindingsHelp",
            OverlayState::SortPicker { .. } => "SortPicker",
            OverlayState::PromptPreview { .. } => "PromptPreview",
            OverlayState::SourceWorktreeSettlement(..) => "SourceWorktreeSettlement",
            OverlayState::SatelliteRegistry(..) => "SatelliteRegistry",
            OverlayState::ManagerTree(..) => "ManagerTree",
            OverlayState::Fleet(..) => "Fleet",
            OverlayState::StandingDirectives(..) => "StandingDirectives",
            OverlayState::GlobalManagerWorkspace(..) => "GlobalManagerWorkspace",
            OverlayState::GlobalDashboard(..) => "GlobalDashboard",
            OverlayState::OperatorNotices(..) => "OperatorNotices",
            OverlayState::TopologyExperiments(..) => "TopologyExperiments",
            OverlayState::TrashBrowser { .. } => "TrashBrowser",
            OverlayState::NotificationBrowser { .. } => "NotificationBrowser",
            OverlayState::RecentCompletions { .. } => "RecentCompletions",
            OverlayState::ProjectForm { .. } => "ProjectForm",
            OverlayState::FileExplorer(..) => "FileExplorer",
            OverlayState::ProviderForm { .. } => "ProviderForm",
            OverlayState::ProviderCredentialForm { .. } => "ProviderCredentialForm",
            OverlayState::McpServerForm { .. } => "McpServerForm",
            OverlayState::McpServerSecretForm { .. } => "McpServerSecretForm",
            OverlayState::HookForm { .. } => "HookForm",
            OverlayState::BudgetPolicyForm { .. } => "BudgetPolicyForm",
            OverlayState::HookConflictPrompt { .. } => "HookConflictPrompt",
            OverlayState::SkillPreview { .. } => "SkillPreview",
            OverlayState::TodoPopup(..) => "TodoPopup",
            OverlayState::Diagnostics => "Diagnostics",
            OverlayState::MemorySearch { .. } => "MemorySearch",
            OverlayState::RenameSession { .. } => "RenameSession",
            OverlayState::QuestionModal { .. } => "QuestionModal",
            OverlayState::InputModal { .. } => "InputModal",
            OverlayState::AiChat { .. } => "AiChat",
            OverlayState::AiCommand { .. } => "AiCommand",
            OverlayState::GraphReview { .. } => "GraphReview",
            OverlayState::Telescope { .. } => "Telescope",
            OverlayState::Dialectic { .. } => "Dialectic",
            OverlayState::ScheduleBrowser { .. } => "ScheduleBrowser",
            OverlayState::ScheduleForm { .. } => "ScheduleForm",
            OverlayState::Terminal => "Terminal",
            OverlayState::RatingOverlay { .. } => "RatingOverlay",
            OverlayState::ModelSwitch(..) => "ModelSwitch",
            OverlayState::SandboxDiff(..) => "SandboxDiff",
            OverlayState::SeedMemory(..) => "SeedMemory",
            OverlayState::SessionInfoPanel { .. } => "SessionInfoPanel",
            OverlayState::CreateEntityForm { .. } => "CreateEntityForm",
            OverlayState::ParentPicker { .. } => "ParentPicker",
        }
    }

    /// One labelled overlay fixture: the routing computed from real state
    /// (or, for manager sub-modes that need daemon-loaded policy state, from
    /// the same facts `manager_help_routing` extracts) and its pinned value.
    struct OverlayFixture {
        label: &'static str,
        /// `Some` for fixtures built from a real `OverlayState`.
        variant: Option<&'static str>,
        routing: HelpRouting,
        expected: HelpRouting,
    }

    fn fixture_app() -> App {
        crate::app::app_test_helpers::with_session_list(1)
    }

    fn state_fixture(
        label: &'static str,
        app: &App,
        overlay: &OverlayState,
        expected: HelpRouting,
    ) -> OverlayFixture {
        OverlayFixture {
            label,
            variant: Some(variant_name(overlay)),
            routing: overlay_help_routing(app, overlay),
            expected,
        }
    }

    fn manager_config() -> rsi_common::harness_manager::HarnessManagerConfigV1 {
        let id = Uuid::new_v4();
        rsi_common::harness_manager::HarnessManagerConfigV1 {
            scope_mode: rsi_common::harness_manager::HarnessManagerScopeModeV1::Selected,
            selected_epic_ids: None,
            group_ids: Vec::new(),
            project_id: Uuid::new_v4(),
            manager_session_id: id,
            current_session_id: Some(id),
            epic_ids: Vec::new(),
            row_version: 1,
            updated_at: chrono::Utc::now(),
        }
    }

    fn manager_overlay(section: rsi_tui_base::overlay::manager_v2::ManagerSection) -> OverlayState {
        use rsi_common::harness_manager_v2::{
            AgentManagerInspectRequestV2, ManagerInspectSectionV2, ManagerInspectionV2,
        };
        let config = manager_config();
        let ledger = rsi_tui_base::overlay::manager_v2::board::BoardState::new(
            config.project_id,
            "Coordination desk".into(),
            AgentManagerInspectRequestV2::default(),
            ManagerInspectionV2 {
                observed_at: chrono::Utc::now(),
                scope_version: 1,
                policy: None,
                section: ManagerInspectSectionV2::Overview,
                rows: Vec::new(),
                next_cursor: None,
                complete: true,
            },
        );
        OverlayState::HarnessManagerV2(Box::new(
            rsi_tui_base::overlay::manager_v2::ManagerSurface {
                project_id: config.project_id,
                identity: "Coordination desk".into(),
                section,
                ledger,
                policy: None,
                config,
            },
        ))
    }

    fn file_explorer(explorer_focused: bool, finder_active: bool) -> OverlayState {
        let mut state = crate::overlay::file_explorer::FileExplorerState::with_entries(
            std::path::PathBuf::from("/tmp"),
            Vec::new(),
            std::env::temp_dir(),
        );
        state.explorer_focused = explorer_focused;
        state.finder.active = finder_active;
        OverlayState::FileExplorer(Box::new(state))
    }

    fn settlement(authorization_active: bool) -> OverlayState {
        OverlayState::SourceWorktreeSettlement(crate::types::SourceWorktreeSettlementOverlayState {
            recent_runs: Vec::new(),
            cohorts: Vec::new(),
            selected_index: 0,
            scroll_offset: 0,
            audit: None,
            receipt: None,
            authorization_input: String::new(),
            authorization_active,
            idempotency_key: None,
            last_error: None,
        })
    }

    fn question(mode: crate::types::PopupMode) -> OverlayState {
        OverlayState::QuestionModal {
            session_id: Uuid::nil(),
            publication_id: None,
            notice: None,
            questions: Vec::new(),
            current_question: 0,
            cursor: Vec::new(),
            selections: Vec::new(),
            textarea: Box::default(),
            mode,
            pending_operator: None,
        }
    }

    fn open_dropdown(app: &App) -> crate::types::ModelDropdownState {
        let mut dropdown = crate::types::ModelDropdownState::new(
            app.selected_provider,
            app.available_models.clone(),
            app.selected_model.as_deref(),
        );
        dropdown.open = true;
        dropdown
    }

    #[inline(never)]
    fn mcp_server_overlay_fixture(secret: bool) -> OverlayState {
        let mut app = fixture_app();
        if secret {
            crate::overlay::mcp_server_form::open_mcp_server_secret_form(
                &mut app,
                "fixture".to_string(),
                false,
            );
        } else {
            crate::overlay::mcp_server_form::open_mcp_server_form(&mut app, None);
        }
        std::mem::replace(&mut app.overlay, OverlayState::None)
    }

    /// One fixture per `OverlayState` variant and per routing-relevant
    /// sub-mode, including every former `None` path (N1-N5).
    #[allow(clippy::too_many_lines)] // One auditable row per state.
    async fn overlay_state_fixtures() -> Vec<OverlayFixture> {
        let app = fixture_app();
        let session_id = app.selected_session_id().expect("fixture session");
        let mut fixtures = Vec::new();
        overlay_fixture_part_01(&app, session_id, &mut fixtures);
        overlay_fixture_part_02(&app, session_id, &mut fixtures);
        overlay_fixture_part_03(&app, session_id, &mut fixtures);
        overlay_fixture_part_04(&app, session_id, &mut fixtures);
        overlay_fixture_part_05(&app, session_id, &mut fixtures);
        Box::pin(overlay_fixture_part_06(&app, session_id, &mut fixtures)).await;
        Box::pin(overlay_fixture_part_07(&app, session_id, &mut fixtures)).await;
        overlay_fixture_part_08(&app, session_id, &mut fixtures);
        overlay_fixture_part_09(&app, session_id, &mut fixtures);
        overlay_fixture_part_10(&app, session_id, &mut fixtures);
        overlay_fixture_part_11(&app, session_id, &mut fixtures);
        overlay_fixture_part_12(&app, session_id, &mut fixtures);
        overlay_fixture_part_13(&app, session_id, &mut fixtures);
        overlay_fixture_part_14(&app, session_id, &mut fixtures);
        overlay_fixture_part_15(&app, session_id, &mut fixtures);
        overlay_fixture_part_16(&app, session_id, &mut fixtures);
        overlay_fixture_part_17(&app, session_id, &mut fixtures);
        overlay_fixture_part_18(&app, session_id, &mut fixtures);
        overlay_fixture_part_19(&app, session_id, &mut fixtures);
        overlay_fixture_part_20(&app, session_id, &mut fixtures);
        fixtures
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_01(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        // N5 catch-all states, each now a named exemption.
        push("None (N5)", &app, OverlayState::None, Exempt(X::NoOverlay));
        push(
            "ScheduleBrowser (N5)",
            &app,
            OverlayState::ScheduleBrowser {
                jobs: Vec::new(),
                selected_index: 0,
                loading: false,
                pending_delete: false,
                paging: Default::default(),
            },
            Exempt(X::RegistryRoute(RegistryOverlayRoute::ScheduleBrowser)),
        );
        {
            let mut app = fixture_app();
            crate::overlay::theme_role_editor::open_theme_role_editor(&mut app, ThemeRole::Accent);
            let overlay = std::mem::replace(&mut app.overlay, OverlayState::None);
            push(
                "ThemeRoleEditor (N5)",
                &app,
                overlay,
                Exempt(X::RegistryRoute(RegistryOverlayRoute::ThemeRoleEditor)),
            );
        }
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_02(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        {
            let mut app = fixture_app();
            crate::overlay::prompt::open_blank_popup(&mut app);
            let overlay = app.input_overlays.pop().expect("blank prompt opens");
            push("Prompt entry", &app, overlay, Routed(C::LaunchPrompt));
            crate::overlay::prompt::open_blank_popup(&mut app);
            let mut overlay = app.input_overlays.pop().expect("blank prompt opens");
            if let OverlayState::Prompt { launch, .. } = &mut overlay {
                launch.open = true;
            }
            push(
                "Prompt settings side",
                &app,
                overlay,
                Routed(C::LaunchSettings),
            );
            let continued = app.selected_session_id().expect("fixture session");
            crate::overlay::prompt::open_continue_popup(&mut app, continued);
            let overlay = std::mem::replace(&mut app.overlay, OverlayState::None);
            push("Continue prompt", &app, overlay, Routed(C::ContinuePrompt));
            crate::overlay::prompt::open_blank_popup(&mut app);
            let mut overlay = app.input_overlays.pop().expect("blank prompt opens");
            if let OverlayState::Prompt { model_dropdown, .. } = &mut overlay {
                *model_dropdown = open_dropdown(&app);
            }
            push(
                "Prompt model dropdown",
                &app,
                overlay,
                Routed(C::ModelPicker),
            );
        }
        push(
            "KeybindingsHelp (N5)",
            &app,
            OverlayState::KeybindingsHelp {
                view: crate::overlay::keybindings_help::HelpView::Contextual,
                scroll_offset: 0,
                filter: String::new(),
                search_active: false,
                origin: HelpOrigin::SessionList,
            },
            Exempt(X::HelpItself),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_03(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        // N2: manager sections, text entry and the catalog picker.
        push(
            "HarnessManagerV2 Board",
            &app,
            manager_overlay(ManagerSection::Board),
            Routed(C::ManagerBoard),
        );
        push(
            "HarnessManagerV2 Decisions",
            &app,
            manager_overlay(ManagerSection::Decisions),
            Routed(C::ManagerDecisions),
        );
        push(
            "HarnessManagerV2 Inbox",
            &app,
            manager_overlay(ManagerSection::Inbox),
            Routed(C::ManagerBoard),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_04(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "HarnessManagerV2 Inspect",
            &app,
            manager_overlay(ManagerSection::Inspect(
                rsi_common::harness_manager_v2::ManagerInspectSectionV2::Health,
            )),
            Routed(C::ManagerBoard),
        );
        push(
            "HarnessManagerV2 Policy",
            &app,
            manager_overlay(ManagerSection::Policy),
            Routed(C::ManagerPolicy),
        );
        drop(push);
        for (label, section, text_entry, picker, expected) in [
            (
                "HarnessManagerV2 text entry (facts)",
                ManagerSection::Board,
                true,
                false,
                Routed(C::ManagerTextEntry),
            ),
            (
                "HarnessManagerV2 policy text entry (facts)",
                ManagerSection::Policy,
                true,
                true,
                Routed(C::ManagerTextEntry),
            ),
            (
                "HarnessManagerV2 catalog picker (N2, facts)",
                ManagerSection::Policy,
                false,
                true,
                Exempt(X::ManagerCatalogPicker),
            ),
        ] {
            fixtures.push(OverlayFixture {
                label,
                variant: None,
                routing: manager_routing(section, text_entry, picker),
                expected,
            });
        }
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_05(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        // N3: settlement authorization active / inactive.
        push(
            "SourceWorktreeSettlement browse",
            &app,
            settlement(false),
            Routed(C::SettlementBrowser),
        );
        push(
            "SourceWorktreeSettlement authorization (N3)",
            &app,
            settlement(true),
            Exempt(X::SettlementAuthorization),
        );
        push(
            "SatelliteRegistry browser",
            &app,
            OverlayState::SatelliteRegistry(Box::new(
                crate::types::SatelliteRegistryOverlayState {
                    placements: Default::default(),
                    registry: rsi_common::satellite::SatelliteRegistryV1 {
                        revision: 0,
                        peers: Vec::new(),
                    },
                    selected_peer: 0,
                    selected_link: 0,
                    selected_session: 0,
                    tab: crate::types::SatelliteRegistryTab::Peers,
                    sessions: None,
                    form: None,
                    last_probe: None,
                    scope_status: None,
                    last_error: None,
                },
            )),
            Exempt(X::SatelliteBrowser),
        );
        push(
            "Standing directives",
            &app,
            OverlayState::StandingDirectives(Box::default()),
            Routed(C::StandingDirectives),
        );
        push(
            "Manager tree",
            &app,
            OverlayState::ManagerTree(Box::default()),
            Exempt(X::ManagerTree),
        );
        push(
            "Fleet",
            &app,
            OverlayState::Fleet(Box::default()),
            Routed(C::Fleet),
        );
        push(
            "Fleet groups",
            &app,
            OverlayState::Fleet(Box::new(rsi_tui_base::overlay::fleet::FleetState {
                focus_groups: true,
                ..Default::default()
            })),
            Routed(C::FleetGroups),
        );
        push(
            "Fleet filter",
            &app,
            OverlayState::Fleet(Box::new(rsi_tui_base::overlay::fleet::FleetState {
                editing: true,
                ..Default::default()
            })),
            Routed(C::FleetFilter),
        );
        push(
            "Fleet sort",
            &app,
            OverlayState::Fleet(Box::new(rsi_tui_base::overlay::fleet::FleetState {
                sorting: true,
                ..Default::default()
            })),
            Routed(C::FleetSort),
        );
        push(
            "Global manager workspace",
            &app,
            OverlayState::GlobalManagerWorkspace(Box::default()),
            Routed(C::GlobalManagerWorkspace),
        );
        push(
            "Global dashboard",
            &app,
            OverlayState::GlobalDashboard(Box::default()),
            Routed(C::GlobalDashboard),
        );
        push(
            "Operator notices",
            &app,
            OverlayState::OperatorNotices(Box::default()),
            Routed(C::OperatorNotices),
        );
        push(
            "Topology experiments",
            &app,
            OverlayState::TopologyExperiments(Box::default()),
            Routed(C::TopologyExperiments),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    async fn overlay_fixture_part_06(
        app: &App,
        session_id: Uuid,
        fixtures: &mut Vec<OverlayFixture>,
    ) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        // N4 and graph modes.
        {
            let mut app = fixture_app();
            let draft = crate::types::GraphDraft::new(
                rsi_graph::format::WorkflowDefinition::new("Fixture"),
                None,
                None,
            );
            let draft_id = draft.draft_id;
            app.graph_drafts.insert(draft_id, draft);
            let review = |mode| OverlayState::GraphReview {
                draft_id,
                selected_node: 0,
                viewport: crate::types::GraphViewport::default(),
                mode,
                edit_history: Vec::new(),
                collapsed: Default::default(),
                edit_buffer: String::new(),
                selected_edge: 0,
                picker_list_state: Default::default(),
                view_origin: Default::default(),
            };
            let camera = GraphCamera::FollowSelection;
            let mut graph_rows = Vec::new();
            let navigate = review(GraphMode::Navigate { camera });
            graph_rows.push((
                "GraphReview empty",
                overlay_help_routing(&app, &navigate),
                Routed(C::GraphEmpty),
            ));
            app.graph_drafts
                .get_mut(&draft_id)
                .expect("draft")
                .workflow
                .nodes
                .push(rsi_graph::format::NodeDef::action("fixture", "Fixture"));
            graph_rows.push((
                "GraphReview navigate",
                overlay_help_routing(&app, &navigate),
                Routed(C::GraphNavigate),
            ));
            let detail = review(GraphMode::Detail { camera });
            graph_rows.push((
                "GraphReview detail",
                overlay_help_routing(&app, &detail),
                Routed(C::GraphDetail),
            ));
            let edit = review(GraphMode::EditField {
                field: crate::types::GraphEditField::Name,
                camera,
            });
            graph_rows.push((
                "GraphReview edit field",
                overlay_help_routing(&app, &edit),
                Routed(C::GraphEditField),
            ));
            let picker = review(GraphMode::Picker {
                kind: crate::types::GraphPickerKind::Topology,
                selected_index: 0,
                previous_mode: crate::types::GraphBrowseMode::Navigate,
                camera,
            });
            graph_rows.push((
                "GraphReview picker",
                overlay_help_routing(&app, &picker),
                Routed(C::GraphPicker),
            ));
            for (label, routing, expected) in graph_rows {
                fixtures.push(OverlayFixture {
                    label,
                    variant: Some("GraphReview"),
                    routing,
                    expected,
                });
            }
        }
        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    async fn overlay_fixture_part_07(
        app: &App,
        session_id: Uuid,
        fixtures: &mut Vec<OverlayFixture>,
    ) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        // N1 (now unreachable by type) and the create-entity sub-modes.
        {
            let app = fixture_app();
            let variants: Vec<(&'static str, Box<dyn Fn(&mut OverlayState)>, HelpRouting)> = vec![
                (
                    "CreateEntityForm name normal (N1)",
                    Box::new(|overlay: &mut OverlayState| {
                        if let OverlayState::CreateEntityForm {
                            focused_field,
                            insert_mode,
                            ..
                        } = overlay
                        {
                            *focused_field = CreateEntityField::Name;
                            *insert_mode = false;
                        }
                    }),
                    Routed(C::CreateEntityNormal),
                ),
                (
                    "CreateEntityForm name insert",
                    Box::new(|overlay: &mut OverlayState| {
                        if let OverlayState::CreateEntityForm {
                            focused_field,
                            insert_mode,
                            ..
                        } = overlay
                        {
                            *focused_field = CreateEntityField::Name;
                            *insert_mode = true;
                        }
                    }),
                    Routed(C::CreateEntityInsert),
                ),
                (
                    "CreateEntityForm body insert",
                    Box::new(|overlay: &mut OverlayState| {
                        if let OverlayState::CreateEntityForm {
                            focused_field,
                            body,
                            ..
                        } = overlay
                        {
                            *focused_field = CreateEntityField::Body;
                            body.mode = PopupMode::Insert;
                        }
                    }),
                    Routed(C::CreateEntityInsert),
                ),
                (
                    "CreateEntityForm body normal",
                    Box::new(|overlay: &mut OverlayState| {
                        if let OverlayState::CreateEntityForm {
                            focused_field,
                            body,
                            ..
                        } = overlay
                        {
                            *focused_field = CreateEntityField::Body;
                            body.mode = PopupMode::Normal;
                        }
                    }),
                    Routed(C::CreateEntityBody),
                ),
                (
                    "CreateEntityForm topology",
                    Box::new(|overlay: &mut OverlayState| {
                        if let OverlayState::CreateEntityForm { focused_field, .. } = overlay {
                            *focused_field = CreateEntityField::Topology;
                        }
                    }),
                    Routed(C::CreateEntityTopology),
                ),
            ];
            let dropdown = open_dropdown(&app);
            let mut variants = variants;
            variants.push((
                "CreateEntityForm model dropdown",
                Box::new(move |overlay: &mut OverlayState| {
                    if let OverlayState::CreateEntityForm { model_dropdown, .. } = overlay {
                        *model_dropdown = Some(dropdown.clone());
                    }
                }),
                Routed(C::ModelPicker),
            ));
            for (label, mutate, expected) in variants {
                let mut app = fixture_app();
                crate::overlay::create_entity_form::open_create_entity_form(
                    &mut app,
                    rsi_common::types::SessionKind::Group,
                    None,
                )
                .await;
                let mut overlay = std::mem::replace(&mut app.overlay, OverlayState::None);
                mutate(&mut overlay);
                push(label, &app, overlay, expected);
            }
        }

        // FileExplorer sub-modes.
        push(
            "FileExplorer viewer focus",
            &app,
            file_explorer(false, false),
            Routed(C::FileExplorerViewerFocus),
        );
        push(
            "FileExplorer finder",
            &app,
            file_explorer(true, true),
            Routed(C::FileExplorerFinder),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_08(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "FileExplorer explorer",
            &app,
            file_explorer(true, false),
            Routed(C::FileExplorer),
        );

        // QuestionModal insert / normal.
        push(
            "QuestionModal insert",
            &app,
            question(PopupMode::Insert),
            Routed(C::QuestionInsert),
        );
        push(
            "QuestionModal normal",
            &app,
            question(PopupMode::Normal),
            Routed(C::QuestionNormal),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_09(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        // Every remaining variant.
        {
            let mut app = fixture_app();
            crate::overlay::command_palette::open_command_palette(&mut app);
            let overlay = std::mem::replace(&mut app.overlay, OverlayState::None);
            push("CommandPalette", &app, overlay, Routed(C::CommandPalette));
        }
        push(
            "HarnessManagerScope",
            &app,
            OverlayState::HarnessManagerScope(Box::new(
                rsi_tui_base::overlay::harness_manager::HarnessManagerScopeState {
                    project_id: Uuid::nil(),
                    project_name: "Project".into(),
                    manager_name: "Manager".into(),
                    manager_session_id: Uuid::nil(),
                    expected_row_version: 0,
                    appointing: false,
                    rows: Vec::new(),
                    selected_epics: std::collections::HashSet::new(),
                    selected_groups: std::collections::HashSet::new(),
                    all_project: false,
                    selected: 0,
                    query: String::new(),
                    searching: false,
                    error: None,
                    carry: None,
                },
            )),
            Routed(C::ManagerScope),
        );
        push(
            "ThemePicker",
            &app,
            OverlayState::ThemePicker {
                selected_index: 0,
                original_index: 0,
            },
            Routed(C::ThemePicker),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_10(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "TextAreaBgEditor",
            &app,
            OverlayState::TextAreaBgEditor {
                input: String::new(),
                error: false,
            },
            Routed(C::TextAreaBgEditor),
        );
        push(
            "DaemonTextEditor",
            &app,
            OverlayState::DaemonTextEditor {
                field: "build_volume_dir".to_string(),
                input: String::new(),
                error: None,
            },
            Routed(C::DaemonTextEditor),
        );
        push(
            "ProjectPicker",
            &app,
            OverlayState::ProjectPicker {
                filter: String::new(),
                selected_index: 0,
                context: crate::types::ProjectPickerContext::GlobalFilter,
            },
            Routed(C::ProjectPicker),
        );
        push(
            "SortPicker",
            &app,
            OverlayState::SortPicker { selected_index: 0 },
            Routed(C::SortPicker),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_11(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "PromptPreview",
            &app,
            OverlayState::PromptPreview { scroll_offset: 0 },
            Routed(C::PromptPreview),
        );
        push(
            "TrashBrowser",
            &app,
            OverlayState::TrashBrowser {
                sessions: Vec::new(),
                items: Vec::new(),
                selected_index: 0,
                scroll_offset: 0,
            },
            Routed(C::TrashBrowser),
        );
        push(
            "NotificationBrowser",
            &app,
            OverlayState::NotificationBrowser {
                selected_index: 0,
                scroll_offset: 0,
            },
            Routed(C::Notifications),
        );
        push(
            "RecentCompletions",
            &app,
            OverlayState::RecentCompletions { selected_index: 0 },
            Routed(C::RecentCompletions),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_12(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "ProjectForm",
            &app,
            OverlayState::ProjectForm {
                focused_field: 0,
                name: String::new(),
                path: String::new(),
                color_index: 0,
                editing_id: None,
                text: Default::default(),
            },
            Routed(C::ProjectForm),
        );
        {
            let mut app = fixture_app();
            crate::overlay::provider_form::open_provider_form(&mut app, None);
            let overlay = std::mem::replace(&mut app.overlay, OverlayState::None);
            push("ProviderForm", &app, overlay, Routed(C::ProviderForm));
        }
        {
            let mut app = fixture_app();
            crate::overlay::provider_credential_form::open_provider_credential_form(
                &mut app,
                rsi_common::provider_credentials::ProviderCredentialSlot::Openrouter,
                false,
            );
            let overlay = std::mem::replace(&mut app.overlay, OverlayState::None);
            push(
                "ProviderCredentialForm",
                &app,
                overlay,
                Routed(C::ProviderCredentialForm),
            );
        }
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_13(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        // Built in a plain helper so each fixture App lives in its own frame,
        // not in this async function's (debug stack overflow).
        push(
            "McpServerForm",
            &app,
            mcp_server_overlay_fixture(false),
            Routed(C::InputModal),
        );
        push(
            "McpServerSecretForm",
            &app,
            mcp_server_overlay_fixture(true),
            Routed(C::InputModal),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_14(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "HookForm",
            &app,
            OverlayState::HookForm {
                focused_field: 0,
                event_idx: None,
                event_name_other: None,
                matcher: String::new(),
                command: String::new(),
                timeout: String::new(),
                editing: None,
                snapshot_revision: String::new(),
                snapshot_hooks: crate::claude_config::ClaudeHooks::new(),
            },
            Routed(C::HookForm),
        );
        {
            let mut app = fixture_app();
            crate::overlay::budget_policy_form::open_budget_policy_form(&mut app, None);
            let overlay = std::mem::replace(&mut app.overlay, OverlayState::None);
            push(
                "BudgetPolicyForm",
                &app,
                overlay,
                Routed(C::BudgetPolicyForm),
            );
        }
        push(
            "HookConflictPrompt",
            &app,
            OverlayState::HookConflictPrompt {
                pending: Box::new(crate::claude_config::PendingHookSave {
                    edit: crate::claude_config::HookEdit::Delete {
                        event: crate::claude_config::HookEvent::Known(
                            crate::claude_config::KnownHookEvent::Stop,
                        ),
                        entry_index: 0,
                        hook_index: 0,
                    },
                    revision: String::new(),
                    hooks: crate::claude_config::ClaudeHooks::new(),
                }),
            },
            Routed(C::HookConflict),
        );
        push(
            "SkillPreview",
            &app,
            OverlayState::SkillPreview {
                name: "skill".into(),
                content: String::new(),
                scroll_offset: 0,
            },
            Routed(C::SkillPreview),
        );
        push(
            "TodoPopup",
            &app,
            OverlayState::TodoPopup(crate::todo_panel::TodoPopupState::default()),
            Routed(C::TodoPopup),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_15(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "Diagnostics",
            &app,
            OverlayState::Diagnostics,
            Routed(C::Diagnostics),
        );
        push(
            "MemorySearch",
            &app,
            OverlayState::MemorySearch {
                query: String::new(),
                results: Vec::new(),
                selected_index: 0,
                loading: false,
            },
            Routed(C::MemorySearch),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_16(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "RenameSession",
            &app,
            OverlayState::RenameSession {
                session_id,
                title: String::new(),
            },
            Routed(C::RenameSession),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_17(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "InputModal",
            &app,
            OverlayState::InputModal {
                overlay_id: Uuid::nil(),
                surface: crate::input_surface::InputSurface::new_insert(),
                session_id,
            },
            Routed(C::InputModal),
        );
        push(
            "AiChat",
            &app,
            OverlayState::AiChat {
                messages: Vec::new(),
                input: String::new(),
                source_text: String::new(),
                source: crate::types::AiAssistantSource::InputBar(session_id),
                in_flight: false,
                scroll_offset: 0,
            },
            Routed(C::AiChat),
        );
        push(
            "AiCommand",
            &app,
            OverlayState::AiCommand {
                command: String::new(),
                source_text: String::new(),
                source: crate::types::AiAssistantSource::InputBar(session_id),
                in_flight: false,
            },
            Routed(C::AiCommand),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_18(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "Telescope",
            &app,
            OverlayState::Telescope {
                root: std::path::PathBuf::from("/tmp"),
                session_id,
                query: String::new(),
                file_cache: Vec::new(),
                results: Vec::new(),
                selected: 0,
            },
            Routed(C::Telescope),
        );
        push(
            "Dialectic",
            &app,
            OverlayState::Dialectic {
                messages: Vec::new(),
                sources: Vec::new(),
                input: String::new(),
                in_flight: false,
                scroll_offset: 0,
                sources_expanded: false,
                project_id: None,
            },
            Routed(C::Dialectic),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_19(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        {
            let mut app = fixture_app();
            crate::overlay::schedule_form::open_schedule_form_new(&mut app);
            let overlay = std::mem::replace(&mut app.overlay, OverlayState::None);
            push("ScheduleForm", &app, overlay, Routed(C::ScheduleForm));
        }
        push(
            "Terminal",
            &app,
            OverlayState::Terminal,
            Routed(C::Terminal),
        );
        push(
            "RatingOverlay",
            &app,
            OverlayState::RatingOverlay {
                session_id,
                selected_rating: None,
            },
            Routed(C::Rating),
        );
    }

    #[inline(never)]
    #[allow(unused_imports, unused_mut, unused_variables, clippy::too_many_lines)] // One auditable row per state.
    fn overlay_fixture_part_20(app: &App, session_id: Uuid, fixtures: &mut Vec<OverlayFixture>) {
        use crate::types::{CreateEntityField, GraphCamera, GraphMode, PopupMode};
        use HelpRouting::{Exempt, Routed};
        use OverlayHelpClass as C;
        use OverlayHelpExemption as X;
        use rsi_tui_base::overlay::manager_v2::ManagerSection;

        let mut push = |label, app: &App, overlay: OverlayState, expected| {
            fixtures.push(state_fixture(label, app, &overlay, expected));
        };

        push(
            "SessionInfoPanel",
            &app,
            OverlayState::SessionInfoPanel { session_id },
            Routed(C::SessionInfo),
        );
        push(
            "ModelSwitch",
            &app,
            OverlayState::ModelSwitch(Box::new(crate::overlay::model_switch::ModelSwitchState {
                session_id,
                options: rsi_common::rpc::SessionModelSwitchOptions {
                    session_id,
                    provider: rsi_common::types::SessionProvider::Claude,
                    model: None,
                    effort: None,
                    model_invocation_id: None,
                    switchable: true,
                    unavailable_reason: None,
                    keeps_context: true,
                    context_note: String::new(),
                    model_allowlist: Vec::new(),
                    pending: None,
                },
                models: Vec::new(),
                model_index: 0,
                efforts: Vec::new(),
                effort_index: 0,
            })),
            Routed(C::ModelSwitch),
        );
        push(
            "SandboxDiff",
            &app,
            OverlayState::SandboxDiff(Box::new(
                rsi_tui_base::sandbox_diff::SandboxDiffView::reading(
                    rsi_tui_base::sandbox_diff::SandboxDiffRequest {
                        session_id,
                        sandbox_root: None,
                        working_dir: std::path::PathBuf::from("/project"),
                    },
                    1,
                ),
            )),
            Routed(C::SandboxDiff),
        );
        push(
            "SeedMemory",
            &app,
            OverlayState::SeedMemory(Box::default()),
            Routed(C::SeedMemory),
        );
        push(
            "SeedMemory correction",
            &app,
            OverlayState::SeedMemory(Box::new(crate::types::SeedMemoryInspector {
                correcting: Some(crate::types::SeedMemoryCorrection::default()),
                ..Default::default()
            })),
            Routed(C::SeedMemoryCorrect),
        );
        push(
            "ParentPicker",
            &app,
            OverlayState::ParentPicker {
                session_id,
                candidates: Vec::new(),
                selected: 0,
                query: String::new(),
            },
            Routed(C::ParentPicker),
        );
    }

    /// T11a: every overlay fixture routes to its pinned value; routed
    /// classes have a catalog route and every exemption is exercised.
    #[tokio::test]
    async fn every_overlay_state_fixture_has_expected_routing() {
        let fixtures = Box::pin(overlay_state_fixtures()).await;
        for fixture in &fixtures {
            assert_eq!(fixture.routing, fixture.expected, "{}", fixture.label);
            match fixture.expected {
                HelpRouting::Routed(class) => assert!(
                    overlay_help_route(class).is_some(),
                    "{} routes to {class:?}, which has a catalog route",
                    fixture.label
                ),
                HelpRouting::Exempt(exemption) => assert!(
                    OverlayHelpExemption::ALL.contains(&exemption),
                    "{} exemption {exemption:?} is listed in ALL",
                    fixture.label
                ),
            }
        }
        let exercised: BTreeSet<usize> = fixtures
            .iter()
            .filter_map(|fixture| match fixture.expected {
                HelpRouting::Exempt(exemption) => Some(exemption.index()),
                HelpRouting::Routed(_) => None,
            })
            .collect();
        assert_eq!(
            exercised,
            (0..OverlayHelpExemption::ALL.len()).collect::<BTreeSet<_>>()
        );
    }

    /// T11f: the fixtures cover exactly the `OverlayState` variants declared
    /// in `rsi-tui-base`'s `types/mod.rs` (#4228 slice 4 moved the enum).
    #[tokio::test]
    async fn overlay_state_fixtures_cover_every_variant() {
        let source = include_str!("../../rsi-tui-base/src/types/mod.rs");
        let start = source
            .find("pub enum OverlayState {")
            .expect("OverlayState enum present");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").expect("enum ends")];
        let declared: BTreeSet<&str> = body
            .lines()
            .skip(1)
            .filter(|line| line.starts_with("    ") && !line.starts_with("     "))
            .map(str::trim_start)
            .filter(|line| line.starts_with(|c: char| c.is_ascii_uppercase()))
            .map(|line| {
                let end = line
                    .find(|c: char| !c.is_ascii_alphanumeric())
                    .unwrap_or(line.len());
                &line[..end]
            })
            .collect();
        let fixtures = Box::pin(overlay_state_fixtures()).await;
        let covered: BTreeSet<&str> = fixtures
            .iter()
            .filter_map(|fixture| fixture.variant)
            .collect();
        assert_eq!(covered, declared);
    }

    /// Every `<Space>` chord of the Normal keymap with the action it runs, by
    /// name. The list below is the one before `<Space>k` (`Cancel pending
    /// retry`) left with the old harness's retry; the keymap now is that list
    /// without that one row, every other chord as it was.
    #[test]
    fn the_space_chords_are_what_they_were_without_space_k() {
        const BEFORE: [(&str, &str); 54] = [
            ("<Space>,", "Open settings"),
            ("<Space>1", "Jump to attention slot N"),
            ("<Space>2", "Jump to attention slot N"),
            ("<Space>3", "Jump to attention slot N"),
            ("<Space>4", "Jump to attention slot N"),
            ("<Space>5", "Jump to attention slot N"),
            ("<Space>6", "Jump to attention slot N"),
            ("<Space>7", "Jump to attention slot N"),
            ("<Space>8", "Jump to attention slot N"),
            ("<Space>9", "Jump to attention slot N"),
            ("<Space>;", "Command palette"),
            ("<Space><Space>", "Find file"),
            ("<Space>C", "Change session project"),
            ("<Space>E", "Create Epic"),
            ("<Space>G", "Create Group"),
            ("<Space>K", "Scheduled jobs"),
            ("<Space>N", "Launch blank session"),
            ("<Space>T", "Choose built-in theme"),
            ("<Space>X", "Emergency stop all"),
            ("<Space>a", "Archive selected session"),
            ("<Space>bb", "System monitor (btop)"),
            ("<Space>c", "Continue selected session"),
            ("<Space>dC", "To-do: copy all commands"),
            ("<Space>da", "To-do: caught up"),
            ("<Space>dc", "To-do: copy command"),
            ("<Space>dd", "To-do: mark done"),
            ("<Space>dj", "To-do: next item"),
            ("<Space>dk", "To-do: previous item"),
            ("<Space>do", "To-do: open link"),
            ("<Space>dr", "To-do: run commands"),
            ("<Space>dt", "Operator to-do panel"),
            ("<Space>du", "To-do: undo close"),
            ("<Space>dv", "To-do: open pop-up"),
            ("<Space>dx", "To-do: dismiss"),
            ("<Space>dy", "To-do: copy command"),
            ("<Space>e", "File explorer"),
            ("<Space>gP", "Prompt creator"),
            ("<Space>gX", "Open trash"),
            ("<Space>gd", "Sandbox diff and bring-back"),
            ("<Space>gg", "Git panel (lazygit)"),
            ("<Space>gq", "Answer waiting question"),
            ("<Space>hc", "Clear operator pause"),
            ("<Space>hs", "Downgrade hard pause to soft"),
            ("<Space>hu", "Clear provider usage hold"),
            ("<Space>i", "Open or focus Issues workspace"),
            ("<Space>k", "Cancel pending retry"),
            ("<Space>mm", "Switch session model / effort"),
            ("<Space>n", "Show attention alerts"),
            ("<Space>p", "Choose project"),
            ("<Space>q", "Close pane"),
            ("<Space>r", "Toggle auto-rotation"),
            ("<Space>s", "Choose sort order"),
            ("<Space>t", "Open in new tab"),
            ("<Space>x", "Commit and push"),
        ];
        let mut chords: Vec<(&str, &str)> = ACTION_DESCRIPTORS
            .iter()
            .flat_map(|descriptor| {
                descriptor
                    .bindings
                    .iter()
                    .filter(|binding| {
                        matches!(binding.route, ActionRoute::Normal)
                            && binding.sequence.starts_with("<Space>")
                    })
                    .map(|binding| (binding.sequence, descriptor.label))
            })
            .collect();
        chords.sort_unstable();
        let after: Vec<(&str, &str)> = BEFORE
            .into_iter()
            .filter(|(sequence, _)| *sequence != "<Space>k")
            .collect();
        assert_eq!(after.len(), 53);
        assert_eq!(chords, after);
    }
}
