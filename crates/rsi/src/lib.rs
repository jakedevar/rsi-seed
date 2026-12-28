pub mod action_handler;
pub mod action_registry;
pub mod agent_session;
pub mod app;
pub use rsi_tui_base::browser;
pub use rsi_tui_base::claude_config;
pub use rsi_tui_base::client;
pub use rsi_tui_base::clipboard;
pub mod commands;
#[cfg(test)]
mod ctrl_c_tests;
#[cfg(test)]
mod e2e_harness_scan_tests;
#[cfg(test)]
mod model_picker_keys_tests;
#[cfg(test)]
mod no_self_start_tests;
#[cfg(test)]
mod seed_names_scan_tests;
#[cfg(test)]
mod settings_chord_keys_tests;
#[cfg(test)]
mod vim_cmdline_tests;
#[cfg(test)]
mod vim_conflict_tests;
#[cfg(test)]
mod vim_recording_tests;
pub use rsi_tui_base::daemon_resources;
pub use rsi_tui_base::draw_stats;
pub mod editing_mode_prompt;
pub mod efficiency_stats;
pub mod event;
pub mod external_reports; // #3789: `:external-reports` operator view.
/// Standard-mode field editing lives in `rsi-tui-base` (#4228); this crate adds
/// the owner key it tracks, which is the focused `OverlayState` variant.
pub mod field_edit {
    pub use rsi_tui_base::field_edit::*;

    /// The `FieldEdit::follow_owner` key for `overlay`: equal for two overlays
    /// of the same variant, different otherwise.
    #[must_use]
    pub fn overlay_owner(overlay: &crate::types::OverlayState) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::hash::DefaultHasher::new();
        std::mem::discriminant(overlay).hash(&mut hasher);
        hasher.finish()
    }

    #[cfg(test)]
    mod tests {
        use crate::types::OverlayState;

        #[test]
        fn overlay_owner_is_one_key_per_overlay_variant() {
            let none = super::overlay_owner(&OverlayState::None);
            assert_eq!(none, super::overlay_owner(&OverlayState::None));
            let terminal = super::overlay_owner(&OverlayState::Terminal);
            assert_eq!(terminal, super::overlay_owner(&OverlayState::Terminal));
            assert_ne!(none, terminal);
            assert_ne!(super::overlay_owner(&OverlayState::Diagnostics), terminal);
        }
    }
}
pub use rsi_tui_base::file_utils;
pub mod file_viewer;
pub use rsi_tui_base::file_viewer_commands;
pub use rsi_tui_base::form_text;
pub use rsi_tui_base::git_gutter;
pub mod harness_keys;
pub mod input_bar;
pub use rsi_tui_base::input_surface;
/// Raw-key dispatch tables live in `rsi-tui-base` (#4228); their tests stay here
/// because they compare the tables with this crate's manual and `event.rs`.
pub mod key_tables {
    pub use rsi_tui_base::key_tables::*;

    #[cfg(test)]
    #[allow(clippy::expect_used)] // Test fixtures fail loudly on a broken invariant.
    mod tests;
}
pub mod keybindings;
pub mod manual;
pub mod mcp_server_rows;
pub use rsi_tui_base::modalkit_types;
pub mod model_control_budgets;
pub mod model_control_stats;
pub(crate) mod model_roles;
pub use rsi_tui_base::notification_stream;
pub mod overlay;
pub use rsi_tui_base::poll_controller;
pub mod portable_cli;
pub mod goal_tree_cli; // #9707: `seed goal status|run|answer|show|link`.
pub mod seed_memory;
pub mod seed_memory_cli;
pub mod todo_run; // #6018: `seed todo run` / `seed todo commands`.
pub use rsi_tui_base::profiling;
pub use rsi_tui_base::prompt_creator;
pub mod export_scan; // #6186: `seed export-scan`, the public export refuses registered identifiers.
pub mod prompt_creator_keys;
pub mod prompt_processor;
mod provider_billing_view;
pub mod provider_credential_rows;
pub mod provider_profile_view;
pub mod report_issue; // #3789: `seed report-issue`, upstream harness reports via gh.
pub mod resolve_review_thread; // #7297: `seed resolve-review-thread`, typed review-thread resolution via gh.
pub use rsi_tui_base::served_methods;
pub mod settings;
pub mod settings_keys;
pub mod settings_registry;
pub mod settings_staging;
#[cfg(test)]
mod standard_inputs_3b_tests;
#[cfg(test)]
mod standard_inputs_tests;
pub mod state;
pub(crate) mod terminal_watchdog;
pub use rsi_tui_base::suggestions;
pub use rsi_tui_base::terminal;
#[cfg(test)]
pub(crate) mod stub_daemon;
#[cfg(test)]
pub(crate) mod seed_memory_stub;
#[cfg(test)]
pub(crate) mod test_support;
pub use rsi_tui_base::todo_panel;
pub mod types;
pub mod ui;
/// Vim emulation lives in `rsi-tui-base` (#4228) with most of its tests; the
/// tests that drive it through this crate's `input_surface` stay here.
pub mod vim_textarea {
    pub use rsi_tui_base::vim_textarea::*;

    #[cfg(test)]
    mod tests;
}
pub mod widget;
