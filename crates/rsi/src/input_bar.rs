//! Input bar key handling for session detail view.
//!
//! Thin wrapper around [`InputSurface`](crate::input_surface) that:
//! - Intercepts caller-specific keys (grammar correction, clipboard paste)
//! - Delegates all editing to the shared `handle_key()` handler
//! - Routes `Submit`/`Close`/`Passthrough` actions back to the app

use crate::app::App;
use crate::input_surface::{self, InputAction, InputSurface, InputSurfaceConfig};
use crate::modalkit_types::InsertStyle;
use crate::types::{OverlayState, Pane, PopupMode};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_tui_base::textarea_cursor::CursorPos;

/// Handle a key event for the input bar.
/// Returns `true` if the key was consumed, `false` if it should be handled normally.
pub async fn handle_input_bar_key(app: &mut App, key: KeyEvent) -> bool {
    // Only handle keys when focused on a session detail pane
    let session_id = match app.focused_pane().cloned() {
        Some(Pane::SessionDetail { session_id }) => session_id,
        _ => return false,
    };

    // Get input bar state
    let Some(state) = app.sessions.get(&session_id) else {
        return false;
    };

    // Standard editing (#1628) has no Normal mode: the composer is always typing.
    let standard = app.standard_editing();
    let mode = if standard {
        PopupMode::Insert
    } else {
        state.input_bar.surface.mode
    };
    let vim_idle = state.input_bar.surface.vim_state.is_idle();

    // Ctrl+Enter submits from any mode (insert or normal)
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Enter {
        submit_input_bar(app, session_id).await;
        return true;
    }

    // Ctrl+Shift+A opens AI chat (Q&A about the text via local model).
    if key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::Char('a') | KeyCode::Char('A'))
        && app.feature_offered(crate::served_methods::DaemonFeature::AiText)
    {
        if app.prompt_processor.is_none() {
            app.notify("AI assistant requires prompt processor (check settings)");
            return true;
        }
        let source_text = {
            let Some(s) = app.sessions.get(&session_id) else {
                return true;
            };
            s.input_bar.surface.content_for_send()
        };
        if source_text.is_empty() {
            app.notify("No text to chat about");
            return true;
        }
        let source = crate::types::AiAssistantSource::InputBar(session_id);
        app.overlay = OverlayState::AiChat {
            messages: Vec::new(),
            input: String::new(),
            source_text,
            source,
            in_flight: false,
            scroll_offset: 0,
        };
        app.mark_dirty();
        return true;
    }

    // Ctrl+A opens AI command input (text transformation via local model).
    // In Standard mode Ctrl+A is select-all, so the AI command moves to
    // Ctrl+Alt+A (#1628).
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && key.code == KeyCode::Char('a')
        && (!standard || key.modifiers.contains(KeyModifiers::ALT))
        && app.feature_offered(crate::served_methods::DaemonFeature::AiText)
    {
        if app.prompt_processor.is_none() {
            app.notify("AI assistant requires prompt processor (check settings)");
            return true;
        }
        let source_text = {
            let Some(s) = app.sessions.get(&session_id) else {
                return true;
            };
            s.input_bar.surface.content_for_send()
        };
        if source_text.is_empty() {
            app.notify("No text to transform");
            return true;
        }
        let source = crate::types::AiAssistantSource::InputBar(session_id);
        app.overlay = OverlayState::AiCommand {
            command: String::new(),
            source_text,
            source,
            in_flight: false,
        };
        app.mark_dirty();
        return true;
    }

    // Ctrl+Y triggers prompt compilation (caller-specific — not in shared handler)
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('y') {
        // Guard: prevent double-trigger while in-flight
        if app
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.input_bar.surface.correction_in_flight)
            || app.input_bar_compile_rx.is_some()
        {
            return true;
        }
        // Guard: require a configured processor
        if app.prompt_processor.is_none() {
            app.notify("No prompt processor configured (set settings.prompt_processor.enabled)");
            return true;
        }
        let input = {
            let Some(s) = app.sessions.get(&session_id) else {
                return true;
            };
            s.input_bar.surface.content_trimmed()
        };
        if input.is_empty() {
            return true;
        }
        if let Some(s) = app.sessions.get_mut(&session_id) {
            s.input_bar.surface.correction_in_flight = true;
        }
        let config = app.settings.prompt_processor.clone();
        let original_input = input.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.input_bar_compile_rx = Some((session_id, original_input, rx));
        tokio::spawn(async move {
            let result = match crate::prompt_processor::build_processor(&config) {
                Some(p) => p.compile(&input).await.map_err(|e| e.to_string()),
                None => Err("Processor disabled".to_string()),
            };
            let _ = tx.send(result);
        });
        app.mark_dirty();
        return true;
    }

    // Ctrl+Shift+G triggers grammar/spelling correction (no restructuring, just fix errors)
    if key
        .modifiers
        .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G'))
    {
        // Guard: prevent double-trigger while in-flight
        if app
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.input_bar.surface.correction_in_flight)
            || app.input_bar_compile_rx.is_some()
        {
            return true;
        }
        // Guard: require a configured processor
        if app.prompt_processor.is_none() {
            app.notify("No prompt processor configured (set settings.prompt_processor.enabled)");
            return true;
        }
        let input = {
            let Some(s) = app.sessions.get(&session_id) else {
                return true;
            };
            s.input_bar.surface.content_trimmed()
        };
        if input.is_empty() {
            return true;
        }
        if let Some(s) = app.sessions.get_mut(&session_id) {
            s.input_bar.surface.correction_in_flight = true;
        }
        let config = app.settings.prompt_processor.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.input_bar_compile_rx = Some((session_id, String::new(), rx));
        tokio::spawn(async move {
            let result = match crate::prompt_processor::build_processor(&config) {
                Some(p) => p
                    .send(crate::prompt_processor::GRAMMAR_SYSTEM_PROMPT, &input)
                    .await
                    .map(|text| crate::prompt_processor::CompileResult {
                        compiled: text,
                        contract: crate::prompt_processor::OutputContract::Complete,
                        layer_validation: crate::prompt_processor::LayerValidation {
                            semantic: true,
                            syntactic: true,
                            deictic: true,
                            discourse: true,
                            pragmatic: true,
                        },
                    })
                    .map_err(|e| e.to_string()),
                None => Err("Processor disabled".to_string()),
            };
            let _ = tx.send(result);
        });
        app.mark_dirty();
        return true;
    }

    // Ctrl+G opens the input modal overlay (quarter-size centered popup)
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('g') {
        open_input_modal(app, session_id);
        return true;
    }

    // Ctrl+V pastes from system clipboard (caller-specific — needs app context)
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
    {
        try_paste_input_bar(app);
        return true;
    }

    // Up/Down arrows always scroll the session detail message container,
    // never the input bar — regardless of insert/normal mode.
    // In Standard mode a multi-line draft moves its cursor first and the
    // surface hands the arrow back at the draft's first/last row.
    if !standard
        && key.modifiers == KeyModifiers::NONE
        && matches!(key.code, KeyCode::Up | KeyCode::Down)
    {
        return false;
    }

    // When the vim machine is mid-sequence (e.g., Space was just pressed and it's waiting
    // for the next key), bypass the input bar entirely so leader sequences like Space+g
    // reach the vim machine even when the input bar has content in normal mode.
    if app.vim_machine_pending && mode == PopupMode::Normal && vim_idle {
        return false;
    }

    // An idle Space starts a global leader sequence even with a draft (an idle
    // `g` does too, but only on an empty draft, which the surface passes
    // through; with a draft it is the surface's own `gg`). A pending surface
    // command owns its next key: f<Space>, fg, r<Space>, dgg, etc.
    if mode == PopupMode::Normal
        && vim_idle
        && key.modifiers == KeyModifiers::NONE
        && key.code == KeyCode::Char(' ')
    {
        return false;
    }

    if handle_session_surface_key(app, session_id, key).await {
        return true;
    }
    // Standard editing (#1628): Esc with no selection and no open completion
    // is handed back by the surface. There is no Normal mode to fall into, and
    // Ctrl-H needs a kitty-protocol terminal, so Esc is the plain-terminal way
    // back to the session list.
    if standard && key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE {
        app.back_to_list();
        app.mark_dirty();
        return true;
    }
    false
}

/// Remove the newest pending image when the draft text is empty and the
/// composer is typing. Returns whether a chip was removed.
fn pop_last_attachment_on_empty_draft(app: &mut App, session_id: uuid::Uuid) -> bool {
    let Some(surface) = app
        .sessions
        .get_mut(&session_id)
        .map(|s| &mut s.input_bar.surface)
    else {
        return false;
    };
    if surface.mode != PopupMode::Insert
        || !surface.content().is_empty()
        || surface.attachments.is_empty()
    {
        return false;
    }
    let last = surface.attachments.len() - 1;
    surface.remove_attachment(last);
    app.notify("Image removed");
    app.mark_dirty();
    true
}

/// Feed `key` to `session_id`'s input bar editor and act on the result:
/// submit sends a continue, close clears the draft. Returns `false` when the
/// caller should handle the key. Shared by the detail pane and the global
/// manager workspace's conversation pane (#1231), which targets a session
/// that is not the focused pane.
pub(crate) async fn handle_session_surface_key(
    app: &mut App,
    session_id: uuid::Uuid,
    key: KeyEvent,
) -> bool {
    // Clone working_dir before mutable borrow to avoid borrow conflicts.
    let working_dir = app
        .sessions
        .get(&session_id)
        .map(|s| s.session.working_dir.clone());

    // The surface follows the operator's live editing mode on every key.
    let standard = app.standard_editing();

    // Backspace in an empty draft drops the last pending image chip, the
    // keyboard twin of clicking its remove control.
    if key.code == KeyCode::Backspace
        && key.modifiers == KeyModifiers::NONE
        && pop_last_attachment_on_empty_draft(app, session_id)
    {
        return true;
    }

    // Delegate to shared InputSurface handler
    let config = InputSurfaceConfig {
        pass_through_unhandled: true,
        available_commands: &app.available_commands,
        working_dir: working_dir.as_deref(),
        submit_on_enter: app.settings.submit_on_enter,
        standard_editing: standard,
        vim_caps: crate::vim_textarea::VimCaps::for_surface(
            crate::vim_textarea::VimSurface::SessionInputBar,
        ),
    };

    // We need to extract the surface, call handle_key, then put it back.
    // This avoids borrow conflicts with app.
    let Some(state) = app.sessions.get_mut(&session_id) else {
        return false;
    };
    let action = input_surface::handle_key(&mut state.input_bar.surface, key, &config);

    match action {
        InputAction::Consumed => {
            app.mark_dirty();
            true
        }
        InputAction::Submit(content) => {
            submit_input_bar_with_content(app, session_id, &content).await;
            true
        }
        InputAction::Close => {
            // Clear input bar content
            if let Some(state) = app.sessions.get_mut(&session_id) {
                state.input_bar.surface.clear();
            }
            app.mark_dirty();
            true
        }
        // In normal mode with no content, or an unhandled vim key: the caller
        // handles it.
        InputAction::Passthrough(_) => false,
        InputAction::CompileDecision {
            accepted,
            context,
            compiled_output,
        } => {
            let params = rsi_common::rpc::SaveCompiledPromptParams {
                session_id: Some(session_id),
                original_input: context.original_input,
                compiled_output,
                contract_status: context.contract_status,
                layer_semantic: context.layer_semantic,
                layer_syntactic: context.layer_syntactic,
                layer_deictic: context.layer_deictic,
                layer_discourse: context.layer_discourse,
                layer_pragmatic: context.layer_pragmatic,
                accepted,
            };
            let _ = app.client.save_compiled_prompt(params).await;
            app.mark_dirty();
            true
        }
    }
}

/// Submit the input bar content as a continue_session query.
async fn submit_input_bar(app: &mut App, session_id: uuid::Uuid) {
    // Guard: prevent submission for archived (read-only) sessions
    if let Some(state) = app.sessions.get(&session_id)
        && state.session.status == rsi_common::types::SessionStatus::Archived
    {
        app.notify("Read-only: unarchive first (U)");
        return;
    }

    let (query, has_attachments) = {
        let Some(state) = app.sessions.get(&session_id) else {
            return;
        };
        (
            state.input_bar.surface.content_for_send(),
            !state.input_bar.surface.attachments.is_empty(),
        )
    };

    if query.is_empty() && !has_attachments {
        return;
    }

    submit_input_bar_with_content(app, session_id, &query).await;
}

/// Submit with already-extracted content (called from shared handler's Submit action).
///
/// `text` is the typed draft; the composer's pending image attachments are
/// appended, in order, as the same `@path` references a pasted image used to
/// leave in the text, so provider delivery and paste retention are unchanged.
async fn submit_input_bar_with_content(app: &mut App, session_id: uuid::Uuid, text: &str) {
    let attachments = app
        .sessions
        .get(&session_id)
        .map(|s| s.input_bar.surface.attachments.clone())
        .unwrap_or_default();
    if text.is_empty() && attachments.is_empty() {
        return;
    }
    let query = app
        .sessions
        .get(&session_id)
        .map(|s| s.input_bar.surface.compose_with_attachments(text))
        .unwrap_or_else(|| text.to_string());
    let query = query.as_str();

    // Guard: prevent submission for archived (read-only) sessions
    if let Some(state) = app.sessions.get(&session_id)
        && state.session.status == rsi_common::types::SessionStatus::Archived
    {
        app.notify("Read-only: unarchive first (U)");
        return;
    }

    // Snapshot the raw lines before clearing so a rejected continue can restore
    // exactly what was typed (`query` has its trailing whitespace trimmed).
    let typed: Vec<String> = app
        .sessions
        .get(&session_id)
        .map(|s| s.input_bar.surface.textarea.lines().to_vec())
        .unwrap_or_default();

    // Clear the textarea and return to normal mode
    if let Some(state) = app.sessions.get_mut(&session_id) {
        state.input_bar.surface.clear();
        // Anchor detail view to bottom so user sees the new prompt immediately
        state.follow_tail = true;
    }

    // Send the query. On rejection put the text back — the surface was cleared
    // above, so without this the user's prompt is destroyed by a transient
    // daemon-side teardown timeout.
    if !app
        .continue_session_outcome(session_id, query)
        .await
        .keeps_prompt_cleared()
    {
        app.restore_continue_lines(session_id, typed);
        if let Some(state) = app.sessions.get_mut(&session_id) {
            state.input_bar.surface.attachments = attachments;
        }
    }
}

/// Enter insert mode for a session's input bar with vim-style cursor positioning.
pub fn enter_insert_mode(app: &mut App, session_id: uuid::Uuid, style: InsertStyle) {
    if let Some(state) = app.sessions.get_mut(&session_id) {
        state.input_bar.surface.enter_insert(style);
    }
    // Track as last viewed session
    app.last_viewed_session = Some(session_id);
    app.push_jumplist(session_id);
}

/// Open the input modal overlay for longer-form input to the current session.
/// The modal is quarter-size, centered, and does NOT show CWD or model name.
/// Transfers any existing input bar text into the modal so they act as one surface.
fn open_input_modal(app: &mut App, session_id: uuid::Uuid) {
    // Transfer input bar content into the modal surface
    let mut surface = if let Some(state) = app.sessions.get_mut(&session_id) {
        let mut content = state.input_bar.surface.content_trimmed();
        // The modal has no attachment strip: carry pending images over as
        // their `@path` references so none is silently dropped.
        let refs = state.input_bar.surface.compose_with_attachments("");
        if !refs.is_empty() {
            if !content.is_empty() {
                content.push(' ');
            }
            content.push_str(&refs);
        }
        // Clear the input bar since text is moving to the modal
        state.input_bar.surface.clear();
        if content.is_empty() {
            InputSurface::new_insert()
        } else {
            InputSurface::new_insert_with_content(content.lines().map(str::to_string).collect())
        }
    } else {
        InputSurface::new_insert()
    };
    surface
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Top);
    surface
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Head);
    app.overlay = OverlayState::InputModal {
        overlay_id: uuid::Uuid::new_v4(),
        surface,
        session_id,
    };
    app.mark_dirty();
}

/// Try to paste clipboard content into the input bar.
/// Automatically enters insert mode if the input bar is focused but in normal mode,
/// so the full paste always lands regardless of current mode.
/// Called from the event loop before the Press-only filter to handle terminals
/// (like Ghostty) that send Ctrl+V as a Release event.
pub fn try_paste_input_bar(app: &mut App) -> bool {
    let session_id = match input_bar_session_if_focused(app) {
        Some(id) => id,
        None => return false,
    };
    let needs_insert = app
        .sessions
        .get(&session_id)
        .map(|s| s.input_bar.surface.mode != PopupMode::Insert)
        .unwrap_or(false);
    if needs_insert {
        enter_insert_mode(app, session_id, InsertStyle::Insert);
    }
    paste_into_input_bar(app, session_id);
    true
}

/// Try to paste pre-read text into the input bar (for bracketed paste).
/// Automatically enters insert mode if the input bar is focused but in normal mode.
pub fn try_paste_text_input_bar(app: &mut App, text: &str) -> bool {
    let session_id = match input_bar_session_if_focused(app) {
        Some(id) => id,
        None => return false,
    };
    let needs_insert = app
        .sessions
        .get(&session_id)
        .map(|s| s.input_bar.surface.mode != PopupMode::Insert)
        .unwrap_or(false);
    if needs_insert {
        enter_insert_mode(app, session_id, InsertStyle::Insert);
    }
    paste_text_into_input_bar(app, session_id, text);
    true
}

/// Returns the focused session ID if the input bar pane is focused (regardless of mode).
fn input_bar_session_if_focused(app: &App) -> Option<uuid::Uuid> {
    let session_id = match app.focused_pane().cloned() {
        Some(Pane::SessionDetail { session_id }) => session_id,
        _ => return None,
    };
    app.sessions.get(&session_id)?;
    Some(session_id)
}

/// Paste clipboard content (image or text) into the input bar textarea.
fn paste_into_input_bar(app: &mut App, session_id: uuid::Uuid) {
    let paste_dir = app.paste_dir.clone();
    match (app.clipboard_reader)(&paste_dir) {
        crate::clipboard::ClipboardContent::Image { path, .. } => {
            attach_pasted_image(app, session_id, path);
            app.notify("Image pasted");
        }
        crate::clipboard::ClipboardContent::Text(text) => {
            paste_text_into_input_bar(app, session_id, &text);
        }
        crate::clipboard::ClipboardContent::Empty => {
            app.notify("Clipboard empty");
        }
    }
}

/// Add a pasted image to the input bar as a chip. The image becomes an
/// attachment beside the input; the draft text is left alone and submit
/// appends the `@path` reference, so delivery and retention are unchanged.
pub(crate) fn attach_pasted_image(app: &mut App, session_id: uuid::Uuid, path: std::path::PathBuf) {
    if let Some(state) = app.sessions.get_mut(&session_id) {
        state.input_bar.surface.add_attachment(path);
    }
}

fn paste_text_into_input_bar(app: &mut App, session_id: uuid::Uuid, text: &str) {
    if let Some(state) = app.sessions.get_mut(&session_id) {
        let normalized = crate::input_surface::normalize_pasted_text(text);
        state.input_bar.surface.insert_pasted_text(&normalized);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::DaemonClient;
    use crate::state::{DevState, PersistedState};
    use crate::types::{Pane, SessionState};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::path::PathBuf;

    fn test_app() -> App {
        DevState::clear();
        PersistedState::default().save();
        let mut app = App::new(DaemonClient::new(PathBuf::from("/tmp/test.sock")));
        if let Some(crate::types::Pane::SessionList {
            selected_index,
            selected_session,
            ..
        }) = app.focused_pane_mut()
        {
            *selected_index = 0;
            *selected_session = None;
        }
        app
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn ctrl_shift_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL | KeyModifiers::SHIFT)
    }

    fn shift_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::SHIFT)
    }

    #[tokio::test]
    async fn pending_vim_commands_capture_space_and_g_through_event_loop() {
        for (keys, start, expected, cursor) in [
            ("f ", 0, "abc def ghi", 3),
            ("t ", 0, "abc def ghi", 2),
            ("dt ", 0, " def ghi", 0),
            ("fg", 0, "abc def ghi", 8),
            ("r ", 0, " bc def ghi", 0),
            ("F ", 10, "abc def ghi", 7),
            ("T ", 10, "abc def ghi", 8),
            ("2f ", 0, "abc def ghi", 7),
            ("di ", 0, "abc def ghi", 0),
            ("dag", 0, "abc def ghi", 0),
        ] {
            let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
            *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
            let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
            surface.textarea.insert_str("abc def ghi");
            surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, start));
            for ch in keys.chars() {
                crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
            }
            let surface = &app.sessions[&id].input_bar.surface;
            assert_eq!(surface.content(), expected, "{keys:?}");
            assert_eq!(surface.textarea.cursor_pos(), (0, cursor), "{keys:?}");
            assert!(surface.vim_state.is_idle(), "{keys:?}");
            assert!(!app.vim_machine_pending, "{keys:?}");
        }
    }

    #[tokio::test]
    async fn idle_g_with_a_draft_stays_the_surface_gg_prefix() {
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("one\ntwo\nthree");
        for ch in "gg".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        let surface = &app.sessions[&id].input_bar.surface;
        // gg keeps the column, clamped to "one" (neovim 'nostartofline';
        // it went to column 0 before #6585 S2).
        assert_eq!(surface.textarea.cursor_pos(), (0, 2));
        assert!(!app.vim_machine_pending);
        assert_eq!(app.vim_machine_prefix, None);
    }

    #[tokio::test]
    async fn pending_delete_captures_gg_in_input_bar() {
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("one\ntwo\nthree");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(1, 0));
        for ch in "dgg".chars() {
            assert!(handle_input_bar_key(&mut app, key(KeyCode::Char(ch))).await);
        }
        assert_eq!(app.sessions[&id].input_bar.surface.content(), "three");
    }

    /// #6585 S2: kernel motions reach the engine while a draft is open (`dj`
    /// is linewise as in neovim, `2G` takes its count), and `X` stays RSI's
    /// INTERRUPT NOW in the input bar (its `VimCaps` leave it off).
    #[tokio::test]
    async fn kernel_motions_reach_the_engine_with_a_draft() {
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("one\ntwo\nthree\nfour");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 1));
        for ch in "dj".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), "three\nfour");
        assert_eq!(surface.textarea.cursor_pos(), (0, 1));
        assert!(surface.vim_state.is_idle());
        for ch in "2G".chars() {
            assert!(handle_input_bar_key(&mut app, key(KeyCode::Char(ch))).await);
        }
        assert_eq!(
            app.sessions[&id].input_bar.surface.textarea.cursor_pos(),
            (1, 1)
        );
        // X passes through to the global keymap instead of editing the draft.
        assert!(!handle_input_bar_key(&mut app, key(KeyCode::Char('X'))).await);
        assert_eq!(app.sessions[&id].input_bar.surface.content(), "three\nfour");
    }

    #[tokio::test]
    async fn alt_d_preserves_a_ctrl_q_block_in_the_session_draft_until_plain_d() {
        use crate::event::step_once;
        use crate::vim_textarea::VisualMode;
        use KeyCode::{Char, Esc};

        let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
        let id = app.filtered_session_order[0];
        app.focus_fetch_inflight.insert(id);
        app.model_segments_fetch_inflight.insert(id);
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        app.poll.sessions_authoritative = true;
        app.clipboard_reader = |_| crate::clipboard::ClipboardContent::Text("abc".into());
        assert!(!app.standard_editing() && !app.any_overlay_active() && !app.vim_machine_pending);
        assert!(matches!(app.focused_pane(), Some(Pane::SessionList { .. })));
        for press in [
            key(Char('e')),
            ctrl_key(Char('v')),
            key(Esc),
            key(Char('0')),
            ctrl_key(Char('q')),
            key(Char('l')),
        ] {
            step_once(&mut app, press).await;
        }
        let check = |app: &App| {
            assert!(
                matches!(app.focused_pane(), Some(Pane::SessionDetail { session_id }) if *session_id == id)
            );
            let surface = &app.sessions[&id].input_bar.surface;
            assert_eq!(surface.content(), "abc");
            assert_eq!(surface.mode, PopupMode::Normal);
            assert_eq!(surface.vim_state.visual, Some(VisualMode::Block));
            assert_eq!(surface.vim_state.visual_anchor, Some((0, 0)));
            assert_eq!(surface.textarea.cursor_pos(), (0, 1));
        };
        check(&app);
        step_once(&mut app, KeyEvent::new(Char('d'), KeyModifiers::ALT)).await;
        check(&app);
        step_once(&mut app, key(Char('d'))).await;
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), "c");
        assert!(surface.vim_state.visual.is_none() && !app.vim_machine_pending);
    }

    #[tokio::test]
    async fn text_objects_reach_the_engine_with_a_draft() {
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("fn(a, b) <x> say \"hi\"");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 0));
        // `di(` before the parentheses takes the next block; `<` after `di`
        // is the object, not the global previous-tab key.
        for ch in "di(di<$vi\"d".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), "fn() <> say \"\"");
        assert!(surface.vim_state.is_idle());
    }

    /// `"x`, `p` / `P` and the `"+` clipboard register reach the engine
    /// with a draft (#6585 S4); `P` arrives shifted, as terminals send it.
    #[tokio::test]
    async fn registers_and_put_reach_the_engine_with_a_draft() {
        struct Clip;
        impl crate::vim_textarea::ClipboardBackend for Clip {
            fn read(&self) -> Option<String> {
                Some("CLIP".to_string())
            }
            fn write(&self, _text: &str) {}
        }
        crate::vim_textarea::clear_registers();
        let previous = crate::vim_textarea::set_clipboard_backend(std::rc::Rc::new(Clip));
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("one two");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 0));
        for ch in "\"ayiww\"a".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        let shifted_p = KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT);
        crate::event::step_once(&mut app, shifted_p).await;
        for ch in "$\"+p".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), "one onetwoCLIP");
        assert!(surface.vim_state.is_idle());
        assert_eq!(
            crate::vim_textarea::read_register('a'),
            Some(crate::vim_textarea::Register::charwise("one"))
        );
        crate::vim_textarea::set_clipboard_backend(previous);
        crate::vim_textarea::clear_registers();
    }

    /// `.` reaches the engine with a draft and repeats a counted delete and
    /// an insert typed in the input bar (#6585 S5).
    #[tokio::test]
    async fn dot_repeat_reaches_the_engine_with_a_draft() {
        crate::vim_textarea::clear_registers();
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("a b c d e f");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 0));
        for ch in "2dw.A!".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        crate::event::step_once(&mut app, key(KeyCode::Esc)).await;
        for ch in "0.".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), "e f!!");
        assert_eq!(surface.mode, PopupMode::Normal);
        assert!(surface.vim_state.is_idle());
        crate::vim_textarea::clear_registers();
    }

    /// #6585 S7: the engine's undo reaches the input bar. A change and its
    /// insert session are one step, and `u` / CTRL-R keep working once `dd`
    /// has emptied the draft (an empty draft passes other keys through).
    #[tokio::test]
    async fn undo_steps_reach_the_engine_and_survive_an_emptied_draft() {
        crate::vim_textarea::clear_registers();
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("fix the bug");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 5));
        for ch in "ciwa".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        crate::event::step_once(&mut app, key(KeyCode::Esc)).await;
        assert_eq!(app.sessions[&id].input_bar.surface.content(), "fix a bug");
        crate::event::step_once(&mut app, key(KeyCode::Char('u'))).await;
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), "fix the bug");
        assert_eq!(surface.textarea.cursor_pos(), (0, 4));
        for ch in "dd".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        assert_eq!(app.sessions[&id].input_bar.surface.content(), "");
        crate::event::step_once(&mut app, key(KeyCode::Char('u'))).await;
        assert_eq!(app.sessions[&id].input_bar.surface.content(), "fix the bug");
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        crate::event::step_once(&mut app, ctrl_r).await;
        assert_eq!(app.sessions[&id].input_bar.surface.content(), "");
        crate::event::step_once(&mut app, key(KeyCode::Char('u'))).await;
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), "fix the bug");
        assert_eq!(surface.vim_state.undo.redo_depth(), 1);
        crate::vim_textarea::clear_registers();
    }

    /// #6585 S6: J, the case operators and CTRL-X reach the engine with a
    /// draft; `>` stays the RSI next-tab binding (conflicts.rs row).
    #[tokio::test]
    async fn join_case_and_decrement_reach_the_engine_with_a_draft() {
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let second = app.tabs[app.active_tab].clone();
        app.tabs.push(second);
        let start_tab = app.active_tab;
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("fix 9\n   bugs");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 0));
        for ch in "JgUU".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        crate::event::step_once(&mut app, ctrl_x).await;
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), "FIX 8 BUGS");
        assert_eq!(surface.textarea.cursor_pos(), (0, 4));
        crate::event::step_once(&mut app, key(KeyCode::Char('>'))).await;
        assert_eq!(app.active_tab, (start_tab + 1) % app.tabs.len());
        assert_eq!(app.sessions[&id].input_bar.surface.content(), "FIX 8 BUGS");
    }

    #[tokio::test]
    async fn star_and_gn_reach_the_engine_and_slash_stays_with_the_session_view() {
        crate::vim_textarea::reset_search_state();
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("fix foo and foo");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 4));
        crate::event::step_once(&mut app, key(KeyCode::Char('*'))).await;
        assert_eq!(
            app.sessions[&id].input_bar.surface.textarea.cursor_pos(),
            (0, 12)
        );
        for ch in "cgnbar".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        crate::event::step_once(&mut app, key(KeyCode::Esc)).await;
        assert_eq!(
            app.sessions[&id].input_bar.surface.content(),
            "fix foo and bar"
        );
        // `/` is the session view's (it opens no vim search line here).
        crate::event::step_once(&mut app, key(KeyCode::Char('/'))).await;
        let surface = &app.sessions[&id].input_bar.surface;
        assert!(surface.vim_state.cmdline.is_none());
        assert_eq!(surface.content(), "fix foo and bar");
    }

    /// #6585 S10: insert-mode CTRL-W, CTRL-R {reg} and CTRL-O reach the
    /// engine through the whole key path; `R` with a draft stays the RSI
    /// rotate binding (conflicts.rs row), so the bar never enters Replace.
    #[tokio::test]
    async fn insert_keys_reach_the_engine_and_r_stays_with_the_session_view() {
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("fix the bug");
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 0));
        crate::event::step_once(&mut app, key(KeyCode::Char('R'))).await;
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.mode, PopupMode::Normal);
        assert_eq!(surface.content(), "fix the bug");
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        // A named register: an unnamed yank would write the system clipboard.
        for ch in "\"ayiwA now".chars() {
            crate::event::step_once(&mut app, key(KeyCode::Char(ch))).await;
        }
        for k in [ctrl('w'), ctrl('r'), key(KeyCode::Char('a'))] {
            crate::event::step_once(&mut app, k).await;
        }
        assert_eq!(
            app.sessions[&id].input_bar.surface.content(),
            "fix the bug fix"
        );
        for k in [ctrl('o'), key(KeyCode::Char('0'))] {
            crate::event::step_once(&mut app, k).await;
        }
        crate::event::step_once(&mut app, key(KeyCode::Char('>'))).await;
        let surface = &app.sessions[&id].input_bar.surface;
        assert_eq!(surface.content(), ">fix the bug fix");
        assert_eq!(surface.mode, PopupMode::Insert);
        crate::vim_textarea::clear_registers();
    }

    #[tokio::test]
    async fn idle_input_bar_still_dispatches_space_and_g_leaders() {
        let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
        app.sessions
            .get_mut(&id)
            .unwrap()
            .input_bar
            .surface
            .textarea
            .insert_str("draft");
        crate::event::step_once(&mut app, key(KeyCode::Char(' '))).await;
        assert_eq!(app.vim_machine_prefix, Some(' '));
        crate::event::step_once(&mut app, key(KeyCode::Char(';'))).await;
        assert!(matches!(app.overlay, OverlayState::CommandPalette { .. }));
        assert_eq!(app.vim_machine_prefix, None);
        app.overlay = OverlayState::None;
        // `g` only reaches the global machine on an empty draft; with a draft
        // it is the surface's `gg` prefix.
        app.sessions.get_mut(&id).unwrap().input_bar.surface.clear();
        crate::event::step_once(&mut app, key(KeyCode::Char('g'))).await;
        assert_eq!(app.vim_machine_prefix, Some('g'));
        crate::event::step_once(&mut app, key(KeyCode::Char('j'))).await;
        assert!(matches!(
            app.focused_pane(),
            Some(Pane::SessionList {
                active_zone: crate::types::SessionListZone::Jobs,
                ..
            })
        ));
        assert_eq!(app.vim_machine_prefix, None);
    }

    /// Assert a Ctrl+Enter was handled as a *submit* whose continue was then
    /// rejected, and that the user's text survived the rejection.
    ///
    /// `test_app` points at a socket with no daemon behind it, so every submit
    /// in these tests takes the failure path. That makes this the regression
    /// guard for the teardown-timeout data loss: the submit path clears the
    /// surface before the RPC, so without restore-on-failure the typed prompt
    /// is destroyed by any rejected continue.
    ///
    /// Checking the notification alongside the content matters — content alone
    /// could not distinguish "submitted, rejected, restored" from "never
    /// submitted at all" (e.g. Ctrl+Enter silently regressing to a newline).
    fn assert_submitted_and_preserved(app: &App, id: uuid::Uuid, expected: &[&str]) {
        let state = app.sessions.get(&id).unwrap();
        assert_eq!(
            state.input_bar.surface.mode,
            PopupMode::Normal,
            "Ctrl+Enter must submit and leave normal mode"
        );
        assert!(
            !app.notifications.is_empty(),
            "a rejected continue must surface an error notification"
        );
        assert_eq!(
            state.input_bar.surface.textarea.lines(),
            expected,
            "a rejected continue must leave the user's typed prompt intact"
        );
    }

    /// Set up a session in detail view with insert mode active.
    fn setup_detail_view(app: &mut App) -> uuid::Uuid {
        let session = rsi_common::types::Session {
            context_fill_pct: None,
            id: uuid::Uuid::new_v4(),
            provider: rsi_common::types::SessionProvider::Claude,
            claude_session_id: None,
            query: "test".to_string(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            description: None,
            short_summary: None,
            pending_question: None,
            pending_archive: false,
            working_dir: PathBuf::from("/tmp"),
            git_branch: None,
            status: rsi_common::types::SessionStatus::Completed,
            project_id: None,
            session_kind: rsi_common::types::SessionKind::Standard,
            pinned_at: None,
            testing_needed_at: None,
            rotation_disabled_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            cost_usd: None,
            duration_ms: None,
            num_turns: None,
            model: None,
            input_tokens: None,
            output_tokens: None,
            context_window: None,
            resolved_context_budget: None,
            usage_limit_hold_until: None,
            total_input_tokens: None,
            total_prompt_tokens: None,
            total_output_tokens: None,
            total_cache_creation_tokens: None,
            total_cache_read_tokens: None,
            stop_reason: None,
            context_usage_confidence: rsi_common::types::ContextUsageConfidence::default(),
            continued_from: None,
            handoff_filepath: None,
            active_task: None,
            group_id: None,
            scheduled_job_id: None,
            pipeline_artifact: None,
            workflow_id: None,
            workflow_id_override: None,
            rotation_depth: 0,
            retry_attempt: None,
            max_retries: None,
            daemon_input_tokens: None,
            daemon_output_tokens: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            rating: None,
            harness_version_hash: None,
            test_passed: None,
            clippy_passed: None,
            turn_count: None,
            retry_count: None,
            approval_wait_ms: None,
            work_time_ms: None,
            approval_started_at: None,
            sandbox_kind: None,
            sandbox_root: None,
            sandbox_branch: None,
            sandbox_cleanup_state: None,
            tag: String::new(),
            tags: Vec::new(),
            parent_id: None,
            lead_session_id: None,
            is_eval: false,
            capability_class: None,
            topology_node_id: None,
            topology_iteration: 0,
            provider_cli_version: None,
            provider_capabilities: Vec::new(),
            thinking_tokens: None,
            service_tier: None,
            cache_creation_1h_tokens: None,
            cache_creation_5m_tokens: None,
            permission_denial_count: None,
            subagent_stats_json: None,
            queued_turn_count: None,
            terminal_reason: None,
            provider_model_mismatch: None,
        };
        let id = session.id;
        app.session_order.push(id);
        app.sessions.insert(id, SessionState::new(session));

        // Switch focused pane to SessionDetail
        let tab = &mut app.tabs[app.active_tab];
        let focused = tab.focused_pane;
        if let Some(pane) = tab.layout.find_pane_mut(focused) {
            *pane = Pane::SessionDetail { session_id: id };
        }

        id
    }

    #[tokio::test]
    async fn test_ctrl_enter_submits_from_insert_mode() {
        let mut app = test_app();
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        // Type some text
        handle_input_bar_key(&mut app, key(KeyCode::Char('h'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('i'))).await;

        // Submit with Ctrl+Enter
        handle_input_bar_key(&mut app, ctrl_key(KeyCode::Enter)).await;

        // Ctrl+Enter must be treated as submit (not a newline) and return to
        // normal mode. `test_app` points at a socket with no daemon behind it,
        // so the continue is REJECTED — which means the typed text must survive
        // rather than being silently eaten. See `assert_submitted_and_preserved`.
        assert_submitted_and_preserved(&app, id, &["hi"]);
    }

    #[tokio::test]
    async fn test_ctrl_enter_submits_from_normal_mode() {
        let mut app = test_app();
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        // Type text then go back to normal mode
        handle_input_bar_key(&mut app, key(KeyCode::Char('h'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('i'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Esc)).await;

        assert_eq!(
            app.sessions.get(&id).unwrap().input_bar.surface.mode,
            PopupMode::Normal
        );

        // Submit with Ctrl+Enter from normal mode
        handle_input_bar_key(&mut app, ctrl_key(KeyCode::Enter)).await;

        assert_submitted_and_preserved(&app, id, &["hi"]);
    }

    #[tokio::test]
    async fn test_plain_enter_submits_in_insert_mode_when_enabled() {
        let mut app = test_app();
        // The default configuration sends the session-detail input bar on Enter.
        assert!(app.settings.submit_on_enter);
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        handle_input_bar_key(&mut app, key(KeyCode::Char('h'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('i'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Enter)).await;

        assert_submitted_and_preserved(&app, id, &["hi"]);
    }

    #[tokio::test]
    async fn test_shift_enter_inserts_newline_in_insert_mode() {
        let mut app = test_app();
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        // Type "a", Shift+Enter, "b" — produces two lines, no submit.
        handle_input_bar_key(&mut app, key(KeyCode::Char('a'))).await;
        handle_input_bar_key(&mut app, shift_key(KeyCode::Enter)).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('b'))).await;

        let state = app.sessions.get(&id).unwrap();
        assert_eq!(state.input_bar.surface.mode, PopupMode::Insert);
        assert_eq!(state.input_bar.surface.textarea.lines(), &["a", "b"]);
    }

    #[tokio::test]
    async fn test_plain_enter_legacy_inserts_newline() {
        let mut app = test_app();
        // Turn the legacy escape hatch on — plain Enter should now insert a newline.
        app.settings.submit_on_enter = false;
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        handle_input_bar_key(&mut app, key(KeyCode::Char('a'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Enter)).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('b'))).await;

        let state = app.sessions.get(&id).unwrap();
        assert_eq!(state.input_bar.surface.mode, PopupMode::Insert);
        assert_eq!(state.input_bar.surface.textarea.lines(), &["a", "b"]);
    }

    /// Regression: continuing a session by typing a prompt intermittently
    /// failed (the daemon's interrupt-then-wait deadline sat below the teardown
    /// worst case), and the submit path cleared the input surface *before* the
    /// RPC — so the failure destroyed the user's prompt outright. Retrying via
    /// QuickContinue appeared to work only because it sends the literal
    /// "continue", silently dropping the real follow-up.
    ///
    /// Multi-line content is the interesting case: restoration rebuilds the
    /// surface from `str::lines()`, so a paragraph must come back with its line
    /// structure intact, not flattened into one line.
    #[tokio::test]
    async fn restores_multiline_prompt_on_failed_continue() {
        let mut app = test_app();
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        handle_input_bar_key(&mut app, key(KeyCode::Char('a'))).await;
        handle_input_bar_key(&mut app, shift_key(KeyCode::Enter)).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('b'))).await;
        handle_input_bar_key(&mut app, ctrl_key(KeyCode::Enter)).await;

        assert_submitted_and_preserved(&app, id, &["a", "b"]);
    }

    /// Submit "hi" from the input bar against a stub daemon that answers the
    /// ContinueSession with `answer`; return the app, session and the request.
    async fn submit_hi_answered_with(
        answer: Result<serde_json::Value, serde_json::Value>,
    ) -> (App, uuid::Uuid, serde_json::Value) {
        let mut app = test_app();
        let id = setup_detail_view(&mut app);
        let (_directory, listener) =
            crate::app::app_test_helpers::connect_app_to_stub_socket(&mut app).await;
        enter_insert_mode(&mut app, id, InsertStyle::Insert);
        handle_input_bar_key(&mut app, key(KeyCode::Char('h'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('i'))).await;
        let (_, request) = tokio::join!(
            handle_input_bar_key(&mut app, ctrl_key(KeyCode::Enter)),
            crate::app::app_test_helpers::answer_next_request(&listener, answer)
        );
        (app, id, request)
    }

    #[tokio::test]
    async fn an_uncertain_continue_keeps_the_input_bar_cleared_and_shows_the_line() {
        let invocation = uuid::Uuid::new_v4();
        for replayed in [false, true] {
            let answer = Err(crate::app::app_test_helpers::turn_attempt_uncertain_error(
                invocation, replayed,
            ));
            let (app, id, request) = submit_hi_answered_with(answer).await;
            assert_eq!(request["method"], "ContinueSession");
            assert_eq!(
                app.sessions
                    .get(&id)
                    .unwrap()
                    .input_bar
                    .surface
                    .textarea
                    .lines(),
                &[""],
                "the attempt was recorded; the text is not put back"
            );
            let short = &invocation.simple().to_string()[..8];
            assert!(
                crate::app::app_test_helpers::notification_texts(&app).contains(&format!(
                    "Attempt recorded; delivery unknown (invocation {short}). Check the transcript before sending again."
                )),
                "{:?}",
                crate::app::app_test_helpers::notification_texts(&app)
            );
        }
    }

    #[tokio::test]
    async fn a_refused_continue_restores_the_input_bar_and_shows_the_daemon_error() {
        let answer = Err(serde_json::json!({"code": -32000, "message": "refused by test"}));
        let (app, id, _) = submit_hi_answered_with(answer).await;
        assert_eq!(
            app.sessions
                .get(&id)
                .unwrap()
                .input_bar
                .surface
                .textarea
                .lines(),
            &["hi"]
        );
        assert!(
            crate::app::app_test_helpers::notification_texts(&app)
                .iter()
                .any(
                    |text| text.starts_with("Continue failed:") && text.contains("refused by test")
                )
        );
    }

    #[tokio::test]
    async fn a_recovery_hold_restores_the_input_bar_and_names_the_way_out() {
        let answer = Err(serde_json::json!({
            "code": -32000, "message": "startup_recovery_preserved",
            "data": {"code": "startup_recovery_preserved", "detail": "held"}
        }));
        let (app, id, _) = submit_hi_answered_with(answer).await;
        assert_eq!(
            app.sessions
                .get(&id)
                .unwrap()
                .input_bar
                .surface
                .textarea
                .lines(),
            &["hi"]
        );
        assert!(
            crate::app::app_test_helpers::notification_texts(&app)
                .contains(&"Held for recovery: interrupt the session to recover it".to_owned())
        );
    }

    #[tokio::test]
    async fn an_accepted_continue_clears_the_input_bar_and_shows_resuming() {
        let (app, id, _) = submit_hi_answered_with(Ok(serde_json::Value::Null)).await;
        assert_eq!(
            app.sessions
                .get(&id)
                .unwrap()
                .input_bar
                .surface
                .textarea
                .lines(),
            &[""]
        );
        assert!(
            crate::app::app_test_helpers::notification_texts(&app)
                .contains(&"Session resuming...".to_owned())
        );
    }

    /// The restore is scoped to the session that failed — it must not leak the
    /// prompt into a different session's input bar.
    #[tokio::test]
    async fn restore_on_failed_continue_does_not_touch_other_sessions() {
        let mut app = test_app();
        let id = setup_detail_view(&mut app);
        let other = setup_detail_view(&mut app);
        assert_ne!(id, other);

        enter_insert_mode(&mut app, id, InsertStyle::Insert);
        handle_input_bar_key(&mut app, key(KeyCode::Char('h'))).await;
        handle_input_bar_key(&mut app, ctrl_key(KeyCode::Enter)).await;

        assert_eq!(
            app.sessions
                .get(&other)
                .unwrap()
                .input_bar
                .surface
                .textarea
                .lines(),
            &[""],
            "a failed continue must not write the prompt into another session"
        );
    }

    #[tokio::test]
    async fn test_ctrl_enter_legacy_still_submits() {
        let mut app = test_app();
        app.settings.submit_on_enter = false;
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        handle_input_bar_key(&mut app, key(KeyCode::Char('h'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('i'))).await;
        handle_input_bar_key(&mut app, ctrl_key(KeyCode::Enter)).await;

        assert_submitted_and_preserved(&app, id, &["hi"]);
    }

    #[tokio::test]
    async fn test_ctrl_enter_empty_does_not_submit() {
        let mut app = test_app();
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        // Submit empty content
        handle_input_bar_key(&mut app, ctrl_key(KeyCode::Enter)).await;

        // No notification (nothing was sent)
        assert!(app.notifications.is_empty());
    }

    #[tokio::test]
    async fn test_ctrl_y_triggers_prompt_compile_shortcut() {
        let mut app = test_app();
        app.prompt_processor = None;
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        handle_input_bar_key(&mut app, key(KeyCode::Char('h'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('i'))).await;
        handle_input_bar_key(&mut app, ctrl_key(KeyCode::Char('y'))).await;

        assert!(
            app.notifications
                .iter()
                .any(|n| n.message.contains("No prompt processor configured"))
        );
    }

    #[tokio::test]
    async fn ai_chat_uses_ctrl_shift_a_without_claiming_ctrl_b() {
        let mut app = test_app();
        app.prompt_processor = None;
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);
        handle_input_bar_key(&mut app, key(KeyCode::Char('x'))).await;

        handle_input_bar_key(&mut app, ctrl_key(KeyCode::Char('b'))).await;
        assert!(app.notifications.is_empty());

        handle_input_bar_key(&mut app, ctrl_shift_key(KeyCode::Char('a'))).await;
        assert!(
            app.notifications
                .iter()
                .any(|notification| notification.message.contains("AI assistant requires"))
        );
    }

    #[tokio::test]
    async fn test_ctrl_y_compile_reaches_normal_mode_input_bar_through_event_loop() {
        let mut app = test_app();
        app.prompt_processor = None;
        let id = setup_detail_view(&mut app);
        enter_insert_mode(&mut app, id, InsertStyle::Insert);

        handle_input_bar_key(&mut app, key(KeyCode::Char('h'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Char('i'))).await;
        handle_input_bar_key(&mut app, key(KeyCode::Esc)).await;

        assert_eq!(
            app.sessions.get(&id).unwrap().input_bar.surface.mode,
            PopupMode::Normal
        );

        crate::event::step_once(&mut app, ctrl_key(KeyCode::Char('y'))).await;

        assert!(
            app.notifications
                .iter()
                .any(|n| n.message.contains("No prompt processor configured"))
        );
    }
}
