//! Provider form overlay input handling (add/edit custom providers).
//!
//! The form saves through the daemon's `PutCustomProvider` (hub #3039). The
//! key goes to the daemon vault and never comes back: editing an existing
//! provider starts with an empty key field, and leaving it empty keeps the
//! stored key.
//!
//! The provider form now uses the shared `InputSurface` editing engine so each
//! field behaves like a vim text area: insert/normal mode, motions, and
//! `Ctrl+Enter` submit. `Tab`/`Shift+Tab` still cycle fields.

use crate::app::App;
use crate::input_surface::{InputAction, InputSurface, InputSurfaceConfig};
use crate::types::{OverlayState, PopupMode};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::CursorMove;
use rsi_tui_base::textarea_cursor::CursorPos;

const TOGGLE_FIELD: usize = 4;

/// Open the provider form overlay to add a new or edit an existing custom provider.
/// Pass `None` to create a new entry, or `Some(entry)` to pre-populate for editing.
pub fn open_provider_form(app: &mut App, entry: Option<&crate::settings::CustomProviderEntry>) {
    let (name, base_url, api_key, default_model, editing_id) = match entry {
        Some(e) => (
            make_surface(&e.name),
            make_surface(&e.base_url),
            make_surface(""),
            make_surface(&e.default_model),
            Some(e.id),
        ),
        None => (
            make_surface(""),
            make_surface(""),
            make_surface(""),
            make_surface(""),
            None,
        ),
    };
    let disable_deferred_tool_loading = entry.is_some_and(|e| e.disable_deferred_tool_loading);

    app.overlay = OverlayState::ProviderForm {
        focused_field: 0,
        name,
        base_url,
        api_key,
        default_model,
        disable_deferred_tool_loading,
        editing_id,
    };
    app.mark_dirty();
}

/// Handle key events inside the ProviderForm overlay.
pub(super) fn handle_provider_form_key(app: &mut App, key: KeyEvent) {
    let submit_on_enter = app.settings.submit_on_enter;
    let standard_editing = app.standard_editing();
    let (editing_id, focused_mode, on_toggle) = match &app.overlay {
        OverlayState::ProviderForm {
            focused_field,
            name,
            base_url,
            api_key,
            default_model,
            editing_id,
            ..
        } => {
            let mode = match *focused_field {
                0 => name.mode,
                1 => base_url.mode,
                2 => api_key.mode,
                3 => default_model.mode,
                _ => PopupMode::Normal,
            };
            (*editing_id, mode, *focused_field == TOGGLE_FIELD)
        }
        _ => return,
    };

    const FIELD_COUNT: usize = 5;
    // The engine's open `/` `:` line takes Tab and Esc too (#6673).
    let line_open = focused_surface(&app.overlay).is_some_and(InputSurface::cmdline_open);

    match key.code {
        _ if line_open => route_to_surface(app, key, submit_on_enter, standard_editing, editing_id),
        KeyCode::BackTab => {
            cycle_field(app, FIELD_COUNT, false);
        }
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
            cycle_field(app, FIELD_COUNT, false);
        }
        KeyCode::Tab => {
            cycle_field(app, FIELD_COUNT, true);
        }
        KeyCode::Esc if focused_mode == PopupMode::Normal => {
            app.overlay = OverlayState::None;
            app.mark_dirty();
        }
        KeyCode::Enter if on_toggle && key.modifiers.contains(KeyModifiers::CONTROL) => {
            submit_provider_form(app, editing_id);
        }
        KeyCode::Char(' ' | 'x' | 'h' | 'l') | KeyCode::Enter | KeyCode::Left | KeyCode::Right
            if on_toggle =>
        {
            toggle_deferred_tool_loading(app);
        }
        _ if on_toggle => {}
        _ => route_to_surface(app, key, submit_on_enter, standard_editing, editing_id),
    }
}

/// Run `key` through the focused field's surface, then show its engine's
/// message (#6673).
fn route_to_surface(
    app: &mut App,
    key: KeyEvent,
    submit_on_enter: bool,
    standard_editing: bool,
    editing_id: Option<uuid::Uuid>,
) {
    let Some(surface) = focused_surface_mut(&mut app.overlay) else {
        return;
    };
    let action = crate::input_surface::handle_key(
        surface,
        key,
        &InputSurfaceConfig {
            pass_through_unhandled: false,
            available_commands: &[],
            working_dir: None,
            submit_on_enter,
            standard_editing,
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::Form,
            ),
        },
    );
    let message = surface.take_engine_message();
    app.notify_engine_message(message);

    match action {
        InputAction::Consumed => {
            app.mark_dirty();
        }
        InputAction::Submit(_) => {
            submit_provider_form(app, editing_id);
        }
        InputAction::Close => {
            app.overlay = OverlayState::None;
            app.mark_dirty();
        }
        InputAction::Passthrough(_) | InputAction::CompileDecision { .. } => {}
    }
}

/// Return the currently focused field surface, if the overlay is a provider form.
pub(crate) fn focused_surface(overlay: &OverlayState) -> Option<&InputSurface> {
    match overlay {
        OverlayState::ProviderForm {
            focused_field,
            name,
            base_url,
            api_key,
            default_model,
            ..
        } => match *focused_field {
            0 => Some(name),
            1 => Some(base_url),
            2 => Some(api_key),
            3 => Some(default_model),
            _ => None,
        },
        _ => None,
    }
}

/// Return the currently focused field surface mutably, if the overlay is a provider form.
pub(crate) fn focused_surface_mut(overlay: &mut OverlayState) -> Option<&mut InputSurface> {
    match overlay {
        OverlayState::ProviderForm {
            focused_field,
            name,
            base_url,
            api_key,
            default_model,
            ..
        } => match *focused_field {
            0 => Some(name),
            1 => Some(base_url),
            2 => Some(api_key),
            3 => Some(default_model),
            _ => None,
        },
        _ => None,
    }
}

/// Return the current mode of the focused provider field.
pub(crate) fn focused_mode(overlay: &OverlayState) -> Option<PopupMode> {
    focused_surface(overlay).map(|surface| surface.mode)
}

fn toggle_deferred_tool_loading(app: &mut App) {
    if let OverlayState::ProviderForm {
        disable_deferred_tool_loading,
        ..
    } = &mut app.overlay
    {
        *disable_deferred_tool_loading = !*disable_deferred_tool_loading;
        app.mark_dirty();
    }
}

fn cycle_field(app: &mut App, field_count: usize, forward: bool) {
    if let OverlayState::ProviderForm { focused_field, .. } = &mut app.overlay {
        if forward {
            *focused_field = (*focused_field + 1) % field_count;
        } else {
            *focused_field = (*focused_field + field_count - 1) % field_count;
        }
        app.mark_dirty();
    }
}

fn make_surface(content: &str) -> InputSurface {
    let mut surface = if content.is_empty() {
        InputSurface::new_insert()
    } else {
        InputSurface::new_insert_with_content(content.lines().map(str::to_string).collect())
    };
    surface.textarea.move_data_cursor(CursorMove::Top);
    surface.textarea.move_data_cursor(CursorMove::Head);
    surface
}

/// Submit the provider form (create or update), then close overlay.
fn submit_provider_form(app: &mut App, editing_id: Option<uuid::Uuid>) {
    // ProviderForm fields are semantically single-line. Strip any newlines that
    // slipped in (e.g. Shift+Enter when `submit_on_enter` is true, or plain
    // Enter when it is false) at the submit boundary so we never persist a
    // multi-line provider name / base_url / api_key / default_model.
    fn one_line(s: String) -> String {
        s.replace('\n', "").trim().to_string()
    }

    let (name, base_url, api_key, default_model, disable_deferred_tool_loading) = match &app.overlay
    {
        OverlayState::ProviderForm {
            name,
            base_url,
            api_key,
            default_model,
            disable_deferred_tool_loading,
            ..
        } => (
            one_line(name.content_for_send()),
            one_line(base_url.content_for_send()),
            one_line(api_key.content_for_send()),
            one_line(default_model.content_for_send()),
            *disable_deferred_tool_loading,
        ),
        _ => return,
    };

    if name.is_empty() {
        app.notify("Provider name required");
        return;
    }
    if base_url.is_empty() {
        app.notify("API URL required");
        return;
    }

    let api_key = if api_key.is_empty() {
        rsi_common::operator_config::CustomProviderKeyChange::Keep
    } else {
        rsi_common::operator_config::CustomProviderKeyChange::Set { secret: api_key }
    };
    app.pending_lc_actions
        .push(crate::modalkit_types::LcAction::PutCustomProvider {
            params: rsi_common::operator_config::PutCustomProviderParams {
                id: editing_id,
                name,
                base_url,
                default_model,
                api_key,
                disable_deferred_tool_loading: Some(disable_deferred_tool_loading),
            },
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
    }

    #[test]
    fn provider_form_toggle_saves_the_deferred_tool_loading_opt_out_7544() {
        let (mut app, _) = crate::app::app_test_helpers::with_session_detail();
        let entry = crate::settings::CustomProviderEntry {
            id: uuid::Uuid::new_v4(),
            name: "Proxy".into(),
            base_url: "https://proxy.example/v1/messages".into(),
            disable_deferred_tool_loading: false,
            ..Default::default()
        };
        open_provider_form(&mut app, Some(&entry));
        let submit = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        for _ in 0..TOGGLE_FIELD {
            handle_provider_form_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        }
        handle_provider_form_key(&mut app, key(' '));
        handle_provider_form_key(&mut app, submit);
        let sent = |app: &App| match app.pending_lc_actions.last() {
            Some(crate::modalkit_types::LcAction::PutCustomProvider { params }) => {
                params.disable_deferred_tool_loading
            }
            other => panic!("expected PutCustomProvider, got {other:?}"),
        };
        assert_eq!(sent(&app), Some(true));

        let flagged = crate::settings::CustomProviderEntry {
            disable_deferred_tool_loading: true,
            ..entry
        };
        open_provider_form(&mut app, Some(&flagged));
        let OverlayState::ProviderForm {
            disable_deferred_tool_loading,
            ..
        } = &app.overlay
        else {
            panic!("provider form closed");
        };
        assert!(*disable_deferred_tool_loading);
        for _ in 0..TOGGLE_FIELD {
            handle_provider_form_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        }
        handle_provider_form_key(&mut app, key(' '));
        handle_provider_form_key(&mut app, submit);
        assert_eq!(sent(&app), Some(false));
    }

    /// The provider form's fields carry the form's `VimCaps` (#6585 S2):
    /// kernel operators edit the field and `X` (free on forms) deletes back.
    #[test]
    fn provider_form_field_edits_with_kernel_operators_and_x() {
        let (mut app, _) = crate::app::app_test_helpers::with_session_detail();
        open_provider_form(&mut app, None);
        if let OverlayState::ProviderForm { name, .. } = &mut app.overlay {
            *name = make_surface("foo bar baz");
            name.mode = PopupMode::Normal;
        }
        for ch in "dwe2X".chars() {
            handle_provider_form_key(&mut app, key(ch));
        }
        let OverlayState::ProviderForm { name, .. } = &app.overlay else {
            panic!("provider form closed");
        };
        assert_eq!(name.content(), "r baz");
        assert_eq!(name.textarea.cursor_pos(), (0, 0));
    }
}
