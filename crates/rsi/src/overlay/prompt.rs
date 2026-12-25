//! Prompt overlay — open, close, submit, draft persistence.
//!
//! Key handling is now delegated to the shared [`InputSurface`](crate::input_surface)
//! via `overlay/mod.rs`. This module provides open/close/submit functions and
//! maintains draft persistence for Blank prompts.

use crate::app::{App, InteractiveLaunchOrigin, LaunchPlacement};
use crate::input_surface::InputSurface;
use crate::types::{OverlayState, PromptPurpose};
use crate::ui::theme;
use ratatui::style::Style;
use ratatui::widgets::Block;
use rsi_common::types::{SandboxKind, SandboxSpec};
use rsi_tui_base::textarea_cursor::CursorPos;

/// Build a [`SandboxSpec`] for git-worktree isolation when `enabled` is true.
/// Returns `None` when sandbox is disabled (preserves pre-sandbox RPC payload shape).
fn sandbox_spec_from_bool(enabled: bool) -> Option<SandboxSpec> {
    if enabled {
        Some(SandboxSpec {
            kind: Some(SandboxKind::GitWorktree),
            branch: None,
        })
    } else {
        None
    }
}

/// The directory a prompt opens in when neither a project nor a session names
/// one: the working directory, or the seed's home when the terminal was started
/// inside the old harness's property (the `@` walk and the command scan root
/// here, `rsi_tui_base::cwd_scan`).
fn fallback_working_dir() -> std::path::PathBuf {
    fallback_working_dir_beside(
        std::env::current_dir().ok(),
        rsi_common::identity::old_harness_property(),
    )
}

fn fallback_working_dir_beside(
    cwd: Option<std::path::PathBuf>,
    property: &rsi_common::identity::old_harness::Property,
) -> std::path::PathBuf {
    let Some(cwd) = cwd else {
        return std::path::PathBuf::from("/");
    };
    if !rsi_tui_base::cwd_scan::readable_beside(&cwd, property) {
        return rsi_common::identity::home();
    }
    cwd
}

/// Submit the prompt content and close the overlay.
/// Used for ContinueSession prompts that live in `app.overlay`.
pub(super) async fn submit_prompt(app: &mut App) -> bool {
    submit_prompt_with_placement(app, LaunchPlacement::CurrentPane).await
}

async fn submit_prompt_with_placement(app: &mut App, placement: LaunchPlacement) -> bool {
    // The prompt directory is for suggestions. Resolve the launch on submit.
    // `typed` is the raw surface content, which a launch carries as its draft
    // lines — `content_for_send` trims trailing whitespace. A ContinueSession
    // prompt needs no copy: it stays open until its continue is answered.
    let (
        query,
        purpose,
        model_override,
        provider_override,
        custom_provider_index,
        sandbox_enabled,
        typed,
        corrected_preview,
        overlay_id,
    ) = match &app.overlay {
        OverlayState::Prompt {
            overlay_id,
            surface,
            purpose,
            model_override,
            provider_override,
            model_dropdown,
            sandbox_enabled,
            ..
        } => (
            surface.content_for_send(),
            purpose.clone(),
            model_override.clone(),
            *provider_override,
            model_dropdown.custom_provider_index,
            *sandbox_enabled,
            surface.textarea.lines().to_vec(),
            surface.corrected_preview.clone(),
            *overlay_id,
        ),
        _ => return false,
    };

    if query.is_empty() {
        // Close the overlay for empty submissions
        app.restore_previous_overlay();
        return false;
    }

    // ContinueSession keeps its existing response-bearing path. Launch
    // purposes remain open until the App-owned task returns a semantic
    // LaunchSession response for this exact overlay identity.
    match purpose.clone() {
        PromptPurpose::ContinueSession(session_id) => {
            // Anchor detail view to bottom so user sees the new prompt immediately
            if let Some(state) = app.sessions.get_mut(&session_id) {
                state.follow_tail = true;
            }
            // The pop-up stays open while the daemon is asked. A continue
            // that failed leaves it as it is, text and cursor, so the
            // operator can send again without retyping; the session's input
            // bar holds a draft of its own and is not touched. An accepted or
            // an uncertain continue closes the pop-up: after those nothing
            // invites a second send.
            let cleared = app
                .continue_session_outcome(session_id, &query)
                .await
                .keeps_prompt_cleared();
            if cleared {
                app.restore_previous_overlay();
            }
            return cleared;
        }
        PromptPurpose::Blank => {
            let sandbox = sandbox_spec_from_bool(sandbox_enabled);
            app.request_blank_launch(
                &query,
                None,
                model_override.as_deref(),
                provider_override,
                custom_provider_index,
                sandbox,
                InteractiveLaunchOrigin::LegacyPrompt {
                    overlay_id,
                    purpose,
                    draft_lines: typed,
                    corrected_preview,
                },
                placement,
            )
        }
        PromptPurpose::CreateTyped { kind, parent_id } => app.request_typed_launch(
            &query,
            model_override.as_deref(),
            provider_override,
            custom_provider_index,
            sandbox_spec_from_bool(sandbox_enabled),
            kind,
            parent_id,
            InteractiveLaunchOrigin::LegacyPrompt {
                overlay_id,
                purpose,
                draft_lines: typed,
                corrected_preview,
            },
            placement,
        ),
    }
}

/// Submit the prompt content, close the overlay, and flag the new session
/// to be opened in a new tab when it arrives from the daemon.
/// Only affects new-session prompts — ContinueSession is submitted normally.
pub(super) async fn submit_prompt_in_new_tab(app: &mut App) {
    let is_launch = matches!(
        &app.overlay,
        OverlayState::Prompt {
            purpose: PromptPurpose::Blank | PromptPurpose::CreateTyped { .. },
            ..
        }
    );
    if is_launch {
        let _ = submit_prompt_with_placement(app, LaunchPlacement::NewTab).await;
    } else {
        let _ = submit_prompt(app).await;
    }
}

/// Submit the prompt content, close the overlay, and flag the new session
/// to be opened in a new split pane when it arrives from the daemon.
pub(super) async fn submit_prompt_in_new_split(app: &mut App) {
    let is_launch = matches!(
        &app.overlay,
        OverlayState::Prompt {
            purpose: PromptPurpose::Blank | PromptPurpose::CreateTyped { .. },
            ..
        }
    );
    if is_launch {
        let _ = submit_prompt_with_placement(app, LaunchPlacement::NewSplit).await;
    } else {
        let _ = submit_prompt(app).await;
    }
}

/// Close the overlay without submitting.
/// Used for ContinueSession prompts that live in `app.overlay`.
pub(super) fn close_overlay(app: &mut App) {
    if let OverlayState::Prompt { overlay_id, .. } = &app.overlay
        && app.interactive_launch_pending_for_overlay(*overlay_id)
    {
        app.notify("Session launch is awaiting daemon acceptance; draft preserved");
        return;
    }
    // Save draft based on purpose
    match &app.overlay {
        OverlayState::Prompt {
            surface,
            purpose: PromptPurpose::Blank,
            ..
        } => {
            let lines: Vec<String> = surface
                .textarea
                .lines()
                .iter()
                .map(|s| s.to_string())
                .collect();
            let has_content = lines.iter().any(|l| !l.is_empty());
            app.blank_draft = if has_content { lines } else { Vec::new() };
        }
        _ => {}
    }
    app.restore_previous_overlay();
}

// === Input overlay stack functions ===

/// Submit the focused input overlay and remove it from the stack.
pub(super) async fn submit_input_overlay(app: &mut App) -> bool {
    submit_input_overlay_with_placement(app, LaunchPlacement::CurrentPane).await
}

async fn submit_input_overlay_with_placement(app: &mut App, placement: LaunchPlacement) -> bool {
    let idx = app.focused_input_idx;
    let (
        query,
        purpose,
        model_override,
        provider_override,
        custom_provider_index,
        sandbox_enabled,
        draft_lines,
        corrected_preview,
        overlay_id,
    ) = match app.input_overlays.get(idx) {
        Some(OverlayState::Prompt {
            overlay_id,
            surface,
            purpose,
            model_override,
            provider_override,
            model_dropdown,
            sandbox_enabled,
            ..
        }) => (
            surface.content_for_send(),
            purpose.clone(),
            model_override.clone(),
            *provider_override,
            model_dropdown.custom_provider_index,
            *sandbox_enabled,
            surface.textarea.lines().to_vec(),
            surface.corrected_preview.clone(),
            *overlay_id,
        ),
        _ => return false,
    };

    if query.is_empty() {
        close_input_overlay(app);
        return false;
    }

    match purpose.clone() {
        PromptPurpose::Blank => {
            let sandbox = sandbox_spec_from_bool(sandbox_enabled);
            app.request_blank_launch(
                &query,
                None,
                model_override.as_deref(),
                provider_override,
                custom_provider_index,
                sandbox,
                InteractiveLaunchOrigin::StackedPrompt {
                    overlay_id,
                    purpose,
                    draft_lines,
                    corrected_preview,
                },
                placement,
            )
        }
        PromptPurpose::CreateTyped { kind, parent_id } => app.request_typed_launch(
            &query,
            model_override.as_deref(),
            provider_override,
            custom_provider_index,
            sandbox_spec_from_bool(sandbox_enabled),
            kind,
            parent_id,
            InteractiveLaunchOrigin::StackedPrompt {
                overlay_id,
                purpose,
                draft_lines,
                corrected_preview,
            },
            placement,
        ),
        _ => false,
    }
}

/// Submit the focused input overlay in a new tab.
pub(super) async fn submit_input_overlay_in_new_tab(app: &mut App) {
    let is_launch = matches!(
        app.focused_input_overlay(),
        Some(OverlayState::Prompt {
            purpose: PromptPurpose::Blank | PromptPurpose::CreateTyped { .. },
            ..
        })
    );
    if is_launch {
        let _ = submit_input_overlay_with_placement(app, LaunchPlacement::NewTab).await;
    } else {
        let _ = submit_input_overlay(app).await;
    }
}

/// Submit the focused input overlay in a new split.
pub(super) async fn submit_input_overlay_in_new_split(app: &mut App) {
    let is_launch = matches!(
        app.focused_input_overlay(),
        Some(OverlayState::Prompt {
            purpose: PromptPurpose::Blank | PromptPurpose::CreateTyped { .. },
            ..
        })
    );
    if is_launch {
        let _ = submit_input_overlay_with_placement(app, LaunchPlacement::NewSplit).await;
    } else {
        let _ = submit_input_overlay(app).await;
    }
}

/// Close the focused input overlay without submitting.
pub(super) fn close_input_overlay(app: &mut App) {
    let idx = app.focused_input_idx;
    if let Some(OverlayState::Prompt { overlay_id, .. }) = app.input_overlays.get(idx)
        && app.interactive_launch_pending_for_overlay(*overlay_id)
    {
        app.notify("Session launch is awaiting daemon acceptance; draft preserved");
        return;
    }
    // Save draft based on purpose
    match app.input_overlays.get(idx) {
        Some(OverlayState::Prompt {
            surface,
            purpose: PromptPurpose::Blank,
            ..
        }) => {
            let lines: Vec<String> = surface
                .textarea
                .lines()
                .iter()
                .map(|s| s.to_string())
                .collect();
            let has_content = lines.iter().any(|l| !l.is_empty());
            app.blank_draft = if has_content { lines } else { Vec::new() };
        }
        _ => {}
    }

    app.remove_focused_input_overlay();
}

/// Create an InputSurface for overlay use (insert mode, overlay-styled).
fn make_overlay_surface(lines: Option<Vec<String>>) -> InputSurface {
    let mut surface = match lines {
        Some(lines) if !lines.is_empty() => InputSurface::new_insert_with_content(lines),
        _ => InputSurface::new_insert(),
    };
    // Apply overlay styling
    surface
        .textarea
        .set_style(Style::default().fg(theme::text()).bg(theme::overlay_bg()));
    surface
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Top);
    surface
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Head);
    surface
}

/// Open the prompt popup overlay for continuing an existing session.
///
/// The popup uses the session's original working directory and is pre-configured
/// to call `continue_session()` on submit.  Lives in `app.overlay` (not the input stack).
pub fn open_continue_popup(app: &mut App, session_id: uuid::Uuid) {
    // Get working dir from the session state
    let working_dir = app
        .sessions
        .get(&session_id)
        .map(|s| s.session.working_dir.clone())
        .unwrap_or_else(fallback_working_dir);

    let mut surface = make_overlay_surface(None);
    surface.textarea.set_block(Block::default());

    let model_dropdown = crate::types::ModelDropdownState::closed(
        app.selected_provider,
        app.available_models.clone(),
        app.selected_model.as_deref(),
    );
    app.overlay = OverlayState::Prompt {
        overlay_id: uuid::Uuid::new_v4(),
        surface,
        working_dir,
        purpose: PromptPurpose::ContinueSession(session_id),
        available_commands: app.available_commands.clone(),
        model_override: None,
        provider_override: None,
        model_dropdown,
        sandbox_enabled: false,
        launch: crate::types::PromptLaunchSettings::default(),
    };
}

/// [`open_continue_popup`] holding `text`, with the cursor after it. For a
/// continue whose text has no place of its own and which failed: the operator
/// sends the text again from the pop-up, or edits it first, and a failure
/// there leaves the pop-up as it is.
pub fn open_continue_popup_with_text(app: &mut App, session_id: uuid::Uuid, text: &str) {
    open_continue_popup(app, session_id);
    let OverlayState::Prompt { surface, .. } = &mut app.overlay else {
        return;
    };
    *surface = make_overlay_surface(Some(text.lines().map(str::to_owned).collect()));
    surface.textarea.set_block(Block::default());
    surface
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Bottom);
    surface
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::End);
}

/// Phase 4: open a typed-leaf prompt popup (Story / Task / Bug …) with an
/// optional hierarchical parent. Pushes to the input overlay stack like Blank.
///
/// Currently unreferenced (P2.2 retired the only call site) — retained for
/// P2.3's potential `p`-overlay reconciliation work. Removing this leaves
/// `PromptPurpose::CreateTyped` constructible only via submit-dispatch sites
/// which never construct it directly, so the variant would also need removal.
/// Keep as-is until P2.3 resolves the typed-prompt reuse question.
#[allow(dead_code)]
pub fn open_typed_prompt(
    app: &mut App,
    kind: rsi_common::types::SessionKind,
    parent_id: Option<uuid::Uuid>,
) {
    let working_dir = app
        .current_project()
        .and_then(|p| p.path.clone())
        .unwrap_or_else(fallback_working_dir);

    let mut surface = make_overlay_surface(None);
    surface.textarea.set_block(Block::default());

    let overlay = OverlayState::Prompt {
        overlay_id: uuid::Uuid::new_v4(),
        surface,
        working_dir,
        purpose: PromptPurpose::CreateTyped { kind, parent_id },
        available_commands: app.available_commands.clone(),
        model_override: None,
        provider_override: None,
        model_dropdown: crate::types::ModelDropdownState::closed(
            app.selected_provider,
            app.available_models.clone(),
            app.selected_model.as_deref(),
        ),
        sandbox_enabled: false,
        launch: crate::types::PromptLaunchSettings::default(),
    };

    app.input_overlays.push(overlay);
    app.focused_input_idx = app.input_overlays.len() - 1;
    app.mark_dirty();
}

/// Open the Blank prompt popup — empty textarea, no pre-filled commands, general purpose.
/// Pushes to the input overlay stack for simultaneous display.
pub fn open_blank_popup(app: &mut App) {
    let working_dir = app
        .current_project()
        .and_then(|p| p.path.clone())
        .unwrap_or_else(fallback_working_dir);

    // Only restore draft when opening the first input overlay
    let draft = if app.input_overlays.is_empty() && !app.blank_draft.is_empty() {
        Some(app.blank_draft.clone())
    } else {
        None
    };
    let mut surface = make_overlay_surface(draft);
    surface.textarea.set_block(Block::default());

    let overlay = OverlayState::Prompt {
        overlay_id: uuid::Uuid::new_v4(),
        surface,
        working_dir,
        purpose: PromptPurpose::Blank,
        available_commands: app.available_commands.clone(),
        model_override: None,
        provider_override: None,
        model_dropdown: crate::types::ModelDropdownState::closed(
            app.selected_provider,
            app.available_models.clone(),
            app.selected_model.as_deref(),
        ),
        // New blank sessions should be isolated unless the user explicitly
        // turns sandboxing off for this modal.
        sandbox_enabled: true,
        launch: crate::types::PromptLaunchSettings::default(),
    };

    app.input_overlays.push(overlay);
    app.focused_input_idx = app.input_overlays.len() - 1;
}

#[cfg(test)]
mod tests {
    use super::make_overlay_surface;
    use crate::types::PopupMode;
    use rsi_tui_base::textarea_cursor::CursorPos;

    #[test]
    fn an_overlay_surface_opens_in_insert_mode_at_the_start_of_its_content() {
        let surface = make_overlay_surface(Some(vec!["first".to_string(), "second".to_string()]));
        assert_eq!(surface.textarea.lines(), ["first", "second"]);
        assert_eq!(surface.textarea.cursor_pos(), (0, 0));
        assert_eq!(surface.mode, PopupMode::Insert);

        let empty = make_overlay_surface(None);
        assert_eq!(empty.textarea.lines(), [""]);
        assert_eq!(empty.mode, PopupMode::Insert);
    }
}

#[cfg(test)]
mod fallback_working_dir_tests {
    use super::*;
    use rsi_common::identity::old_harness::Property;
    use std::path::PathBuf;

    #[test]
    fn a_working_directory_inside_the_old_property_is_not_the_prompt_root() {
        let old = PathBuf::from("/nonexistent-user-home/u/.rsi/sandboxes/aaaa");
        let property = Property::for_user_homes(&[PathBuf::from("/nonexistent-user-home/u")]);
        assert_eq!(
            fallback_working_dir_beside(Some(old), &property),
            rsi_common::identity::home()
        );
    }

    #[test]
    fn any_other_working_directory_is_kept() {
        let property = Property::for_user_homes(&[PathBuf::from("/nonexistent-user-home/u")]);
        let work = PathBuf::from("/nonexistent-user-home/u/work/project");
        assert_eq!(
            fallback_working_dir_beside(Some(work.clone()), &property),
            work
        );
        assert_eq!(
            fallback_working_dir_beside(None, &property),
            PathBuf::from("/")
        );
    }
}
