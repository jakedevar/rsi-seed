//! TUI modules below `App` (#4228, the `rsi` crate split).
//!
pub mod action_registry;
pub mod browser;
pub mod claude_config;
pub mod client;
pub mod clipboard;
pub mod cwd_scan;
pub mod daemon_resources;
pub mod draw_stats;
pub mod field_edit;
pub mod file_utils;
pub mod file_viewer_commands;
pub mod form_text;
pub mod git_gutter;
pub mod input_surface;
pub mod key_tables;
pub mod modalkit_types;
pub mod model_catalog;
pub mod notification_stream;
pub mod poll_controller;
pub mod profiling;
pub mod prompt_creator;
pub mod provider_profile_view;
pub mod sandbox_diff;
pub mod served_methods;
pub mod settings;
pub mod settings_registry;
pub mod settings_staging;
pub mod suggestions;
pub mod terminal;
#[cfg(test)]
mod test_support;
pub mod textarea_cursor;
#[cfg(any(test, feature = "test-support"))]
pub mod theme_test_support;
pub mod todo_panel;
pub mod types;
pub mod vim_textarea;

/// Reusable widgets below `App`.
pub mod widget {
    pub mod model_dropdown;
}

/// Overlay state that holds no `App` handler: the list cursor and
/// the file explorer's state/operations.
pub mod overlay {
    pub mod daemon_text_editor;
    pub mod fleet;
    pub mod global_dashboard;
    pub mod global_manager_command;
    pub mod global_manager_workspace;
    pub mod global_manager_workspace_launch;
    pub mod gm_budget;
    pub mod grant_editor;
    pub mod harness_manager;
    pub mod keybindings_help;
    pub mod launch_settings;
    pub mod list;
    pub mod manager_coverage;
    pub mod manager_tree;
    pub mod manager_v2;
    pub mod model_switch;
    pub mod operator_notices;
    pub mod standing_directives;
    pub mod topology_experiments;

    pub mod file_explorer {
        pub mod fs_ops;
        pub mod state;
    }
}

/// Reusable theme, layout and projection code: no `App` or view state.
pub mod ui {
    pub mod glyphs;
    pub mod navigator_layout;
    pub mod theme;
    pub mod theme_roles;
    pub mod tool_projection;

    pub mod overlay {
        pub mod graph_layout;
    }
}
