//! Settings side ("back") of a new-session prompt and the prompt's own help.
//!
//! A launch prompt keeps its text on the front. `Ctrl+O` (any mode) or `Tab`
//! (normal mode) flips it to a short settings list: model, effort and
//! sandbox. `?` in normal mode opens contextual help for whichever side is
//! showing, so the modal itself carries no key hints.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::App;
use crate::types::{OverlayState, PopupMode, PromptPurpose};

/// One row of the settings side, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchSettingRow {
    Model,
    Effort,
    Sandbox,
}

impl LaunchSettingRow {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Model => "Model",
            Self::Effort => "Effort",
            Self::Sandbox => "Sandbox",
        }
    }

    /// One-line explanation shown under the list for the selected row.
    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Model => "Provider and model for this launch only.",
            Self::Effort => "Reasoning effort for new launches of this model.",
            Self::Sandbox => "Run in its own git worktree on a seed/<session> branch.",
        }
    }

    /// Rows whose value steps through a list (rendered with `‹ ›`).
    pub(crate) const fn cycles(self) -> bool {
        matches!(self, Self::Effort)
    }
}

/// Which prompt a key is routed to: the regular overlay slot (`app.overlay`)
/// or one entry of the input-overlay stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptSlot {
    Regular,
    Input(usize),
}

impl PromptSlot {
    fn get(self, app: &App) -> Option<&OverlayState> {
        match self {
            Self::Regular => Some(&app.overlay),
            Self::Input(index) => app.input_overlays.get(index),
        }
        .filter(|overlay| matches!(overlay, OverlayState::Prompt { .. }))
    }

    fn get_mut(self, app: &mut App) -> Option<&mut OverlayState> {
        match self {
            Self::Regular => Some(&mut app.overlay),
            Self::Input(index) => app.input_overlays.get_mut(index),
        }
        .filter(|overlay| matches!(overlay, OverlayState::Prompt { .. }))
    }
}

/// Whether a prompt launches a session and therefore has a settings side.
/// Matches the purposes the Ctrl+E / Ctrl+B / Ctrl+M controls apply to.
#[must_use]
pub const fn has_settings_side(purpose: &PromptPurpose) -> bool {
    matches!(purpose, PromptPurpose::Blank)
}

/// The rows the settings side shows for this prompt, top to bottom.
#[must_use]
pub(crate) fn setting_rows(purpose: &PromptPurpose) -> Vec<LaunchSettingRow> {
    if !has_settings_side(purpose) {
        return Vec::new();
    }
    vec![
        LaunchSettingRow::Model,
        LaunchSettingRow::Effort,
        LaunchSettingRow::Sandbox,
    ]
}

pub(crate) fn is_help_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('?')
        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
}

fn is_flip_chord(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('o' | 'O')) && key.modifiers == KeyModifiers::CONTROL
}

/// Chords the settings side leaves to the prompt's regular handlers: launch,
/// launch into a tab or split, close, and the effort / sandbox / model
/// controls. Everything else is a settings key or ignored, so nothing typed
/// on the back side edits the hidden prompt text.
fn passes_through_settings_side(key: KeyEvent) -> bool {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    match key.code {
        KeyCode::Enter | KeyCode::Char('t' | 's') => true,
        KeyCode::Char('q' | 'b' | 'e' | 'E' | 'm' | 'M') => key.modifiers == KeyModifiers::CONTROL,
        _ => false,
    }
}

/// Handle a prompt's own `?` help, the settings flip, and every key while the
/// settings side shows. Returns `true` when the key was consumed; `false`
/// leaves it to the prompt's regular handlers (submit, close, Ctrl controls,
/// text editing).
pub(crate) fn handle_prompt_launch_keys(app: &mut App, slot: PromptSlot, key: KeyEvent) -> bool {
    let Some(OverlayState::Prompt {
        surface,
        purpose,
        launch,
        model_dropdown,
        ..
    }) = slot.get(app)
    else {
        return false;
    };
    let settings_side = launch.open;
    let flippable = has_settings_side(purpose);
    // A plain key in normal mode is a command only when no vim command is
    // half-typed: `f?` still searches for `?`.
    let idle_normal = surface.mode == PopupMode::Normal && surface.vim_state.is_idle();

    if is_help_key(key) && (model_dropdown.open || settings_side || idle_normal) {
        super::keybindings_help::open_contextual_help(app);
        return true;
    }
    let tab_flip =
        key.code == KeyCode::Tab && key.modifiers.is_empty() && (settings_side || idle_normal);
    if flippable && (is_flip_chord(key) || tab_flip) {
        set_settings_side(app, slot, !settings_side);
        return true;
    }
    if !settings_side {
        return false;
    }
    if passes_through_settings_side(key) {
        return false;
    }
    if super::is_chord_of_a_character(key) {
        app.mark_dirty();
        return true;
    }
    match key.code {
        KeyCode::Esc => set_settings_side(app, slot, false),
        KeyCode::Char('j') | KeyCode::Down => move_selection(app, slot, Move::Next),
        KeyCode::Char('k') | KeyCode::Up => move_selection(app, slot, Move::Previous),
        KeyCode::Char('g') | KeyCode::Home => move_selection(app, slot, Move::First),
        KeyCode::Char('G') | KeyCode::End => move_selection(app, slot, Move::Last),
        KeyCode::Char('h') | KeyCode::Left => change_selected(app, slot, Step::Back),
        KeyCode::Char('l') | KeyCode::Right => change_selected(app, slot, Step::Forward),
        KeyCode::Char(' ') | KeyCode::Enter => change_selected(app, slot, Step::Activate),
        _ => {}
    }
    app.mark_dirty();
    true
}

/// Show (`open`) or hide the settings side, keeping the selection in range.
/// The prompt keeps its editing mode, so flipping back resumes typing.
pub(crate) fn set_settings_side(app: &mut App, slot: PromptSlot, open: bool) {
    if let Some(OverlayState::Prompt {
        surface,
        purpose,
        launch,
        ..
    }) = slot.get_mut(app)
    {
        if open && !has_settings_side(purpose) {
            return;
        }
        launch.open = open;
        let rows = setting_rows(purpose).len();
        launch.selected = launch.selected.min(rows.saturating_sub(1));
        surface.suggestions_visible = false;
    }
    app.mark_dirty();
}

#[derive(Debug, Clone, Copy)]
enum Move {
    Next,
    Previous,
    First,
    Last,
}

fn move_selection(app: &mut App, slot: PromptSlot, movement: Move) {
    let Some(OverlayState::Prompt {
        purpose, launch, ..
    }) = slot.get_mut(app)
    else {
        return;
    };
    let last = setting_rows(purpose).len().saturating_sub(1);
    launch.selected = match movement {
        Move::Next => (launch.selected + 1).min(last),
        Move::Previous => launch.selected.saturating_sub(1),
        Move::First => 0,
        Move::Last => last,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Back,
    Forward,
    /// Space / Enter: toggle, open, or step forward.
    Activate,
}

fn selected_row(app: &App, slot: PromptSlot) -> Option<LaunchSettingRow> {
    let Some(OverlayState::Prompt {
        purpose, launch, ..
    }) = slot.get(app)
    else {
        return None;
    };
    setting_rows(purpose).get(launch.selected).copied()
}

/// Whether plain Space on this prompt reaches `toggle_model_picker`: the
/// settings side shows and its Model row is selected. With the prompt's model
/// picker open, that Space closes the picker (#1380).
pub(crate) fn space_toggles_model_picker(app: &App, slot: PromptSlot) -> bool {
    let Some(OverlayState::Prompt { launch, .. }) = slot.get(app) else {
        return false;
    };
    launch.open && selected_row(app, slot) == Some(LaunchSettingRow::Model)
}

fn change_selected(app: &mut App, slot: PromptSlot, step: Step) {
    match selected_row(app, slot) {
        Some(LaunchSettingRow::Model) => toggle_model_picker(app, slot),
        Some(LaunchSettingRow::Effort) => step_effort(app, slot, step != Step::Back),
        Some(LaunchSettingRow::Sandbox) => toggle_sandbox(app, slot),
        None => {}
    }
}

fn toggle_model_picker(app: &mut App, slot: PromptSlot) {
    let opened = if let Some(OverlayState::Prompt { model_dropdown, .. }) = slot.get_mut(app) {
        model_dropdown.toggle();
        model_dropdown.open
    } else {
        false
    };
    if opened {
        app.needs_model_refresh = true;
    }
}

fn step_effort(app: &mut App, slot: PromptSlot, forward: bool) {
    let (model_override, provider_override) = match slot.get(app) {
        Some(OverlayState::Prompt {
            model_override,
            provider_override,
            ..
        }) => (model_override.clone(), *provider_override),
        _ => return,
    };
    super::step_effort(app, model_override.as_deref(), provider_override, forward);
}

fn toggle_sandbox(app: &mut App, slot: PromptSlot) {
    if app.sandbox_fixed_on() {
        app.notify(App::SANDBOX_FIXED_NOTICE);
        return;
    }
    if !app.poll.sandbox_supported {
        app.notify("Sandbox unavailable: the daemon does not advertise sandbox support");
        return;
    }
    if let Some(OverlayState::Prompt {
        sandbox_enabled, ..
    }) = slot.get_mut(app)
    {
        *sandbox_enabled = !*sandbox_enabled;
    }
}

#[cfg(test)]
mod tests;
