//! Key handlers for the Prompt Creator/Editor view.
//!
//! Intercepts all keys when the focused pane is `Pane::PromptCreator`.
//! In list mode: j/k navigate, Enter opens editor, Ctrl+n creates new,
//! d deletes, m toggles model dropdown, q closes.
//! In editor mode: delegates to the file viewer's InputSurface.
//!
//! Prompts are read and written through the daemon's operator prompt-file
//! RPCs (hub #3040), never the local disk; `d` moves a prompt to the daemon's
//! recoverable trash.

use crate::app::App;
use crate::types::{FileViewerState, Pane};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Whether `key` carries neither Control nor Alt. The creator's letters
/// (`q` `j` `k` `d` `m`) act only then: a chord of one of them is not the
/// letter (#1380).
fn is_plain(key: KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Handle a key event when the prompt creator view is focused.
/// Returns `true` if the key was consumed.
pub async fn handle_prompt_creator_key(app: &mut App, key: KeyEvent) -> bool {
    // Model dropdown open — handle dropdown keys first
    if let Some(ref mut dropdown) = app.prompt_creator_state.model_dropdown {
        if dropdown.open {
            return handle_model_dropdown_key(app, key);
        }
    }

    if app.prompt_creator_state.editing {
        handle_editor_key(app, key).await
    } else {
        handle_list_key(app, key).await
    }
}

/// Handle keys in the prompt list view.
async fn handle_list_key(app: &mut App, key: KeyEvent) -> bool {
    let plain = is_plain(key);
    match key.code {
        KeyCode::Char('q') if plain => {
            close_prompt_creator(app);
            true
        }

        KeyCode::Char('j') | KeyCode::Down if plain || key.code == KeyCode::Down => {
            let len = app.prompt_creator_state.prompts.len();
            if len > 0 && app.prompt_creator_state.selected_index + 1 < len {
                app.prompt_creator_state.selected_index += 1;
            }
            true
        }

        KeyCode::Char('k') | KeyCode::Up if plain || key.code == KeyCode::Up => {
            if app.prompt_creator_state.selected_index > 0 {
                app.prompt_creator_state.selected_index -= 1;
            }
            true
        }

        KeyCode::Enter => {
            if !app.prompt_creator_state.prompts.is_empty() {
                let prompt = app.prompt_creator_state.prompts
                    [app.prompt_creator_state.selected_index]
                    .clone();
                open_prompt_editor(app, &prompt.filename, &prompt.path).await;
            }
            true
        }

        KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let name = crate::prompt_creator::new_prompt_name(std::time::SystemTime::now());
            match app
                .client
                .put_prompt_file(&name, crate::prompt_creator::NEW_PROMPT_CONTENT, true)
                .await
            {
                Ok(_) => {
                    app.refresh_prompts().await;
                    let index = app
                        .prompt_creator_state
                        .prompts
                        .iter()
                        .position(|prompt| prompt.filename == name);
                    app.prompt_creator_state.selected_index = index.unwrap_or(0);
                    let path = index
                        .map(|i| app.prompt_creator_state.prompts[i].path.clone())
                        .unwrap_or_else(|| std::path::PathBuf::from(&name));
                    open_prompt_editor(app, &name, &path).await;
                }
                Err(e) => {
                    app.notify_error(format!("Failed to create prompt: {e}"));
                }
            }
            true
        }

        KeyCode::Char('d') if plain => {
            if !app.prompt_creator_state.prompts.is_empty() {
                let name = app.prompt_creator_state.prompts
                    [app.prompt_creator_state.selected_index]
                    .filename
                    .clone();
                match app.client.delete_prompt_file(&name).await {
                    Ok(deleted) => {
                        let trash = deleted.trash_path;
                        app.notify_success(format!("Moved {name} to trash: {trash}"));
                        app.refresh_prompts().await;
                    }
                    Err(e) => app.notify_error(format!("Failed to delete prompt: {e}")),
                }
            }
            true
        }

        KeyCode::Char('m') if plain => {
            if let Some(ref mut dropdown) = app.prompt_creator_state.model_dropdown {
                dropdown.toggle();
            }
            true
        }

        _ => true, // consume all keys in prompt creator
    }
}

/// Handle keys in the editor view. In Standard editing an Esc the surface
/// answers with Close does not close a prompt with unsaved changes: nothing
/// changes and one notice names Ctrl-S and Ctrl-Q (#1380).
async fn handle_editor_key(app: &mut App, key: KeyEvent) -> bool {
    // The engine's open `/` `?` `:` line (or a half-typed command, `fq`)
    // takes every key, Ctrl+S and `q` included (#6673).
    let awaits_key = app
        .prompt_creator_viewer
        .as_ref()
        .is_some_and(|v| v.surface.cmdline_open() || v.surface.vim_state.awaits_key());

    // Ctrl+S: save
    if !awaits_key
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && key.code == KeyCode::Char('s')
    {
        save_current_prompt(app).await;
        return true;
    }

    // Check if viewer is in normal mode for 'q' to close
    let is_normal = app
        .prompt_creator_viewer
        .as_ref()
        .map(|v| v.surface.mode == crate::types::PopupMode::Normal)
        .unwrap_or(false);

    let insert_ctrl_o_waits_for_its_command = app
        .prompt_creator_viewer
        .as_ref()
        .is_some_and(|v| v.surface.vim_state.ctrl_o.is_some());

    if is_normal
        && !awaits_key
        && !insert_ctrl_o_waits_for_its_command
        && is_plain(key)
        && key.code == KeyCode::Char('q')
    {
        // Close editor, return to list
        app.prompt_creator_state.editing = false;
        app.prompt_creator_viewer = None;
        app.refresh_prompts().await;
        return true;
    }

    // Delegate to the file viewer's InputSurface
    let standard = app.standard_editing();
    let mut closed = false;
    let mut esc_kept_the_unsaved_prompt = false;
    let mut message = None;
    let mut ex = None;
    if let Some(ref mut viewer) = app.prompt_creator_viewer {
        let content_before = viewer.surface.content();
        let config = crate::input_surface::InputSurfaceConfig {
            pass_through_unhandled: false,
            available_commands: &[],
            working_dir: None,
            // Prompt files are documents; Enter always inserts a line break.
            submit_on_enter: false,
            standard_editing: standard,
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::PromptCreator,
            ),
        };

        let action = crate::input_surface::handle_key(&mut viewer.surface, key, &config);
        match action {
            crate::input_surface::InputAction::Consumed => {
                // Mark dirty on any edit in insert mode
                if viewer.surface.mode == crate::types::PopupMode::Insert {
                    viewer.dirty = true;
                }
                // Invalidate highlight cache
                viewer.content_version += 1;
            }
            crate::input_surface::InputAction::Close => {
                esc_kept_the_unsaved_prompt = standard && key.code == KeyCode::Esc && viewer.dirty;
                closed = !esc_kept_the_unsaved_prompt;
            }
            _ => {}
        }
        // A normal-mode change (`dd`, `:s`) is unsaved work too.
        if viewer.surface.content() != content_before {
            viewer.dirty = true;
        }
        // Draw the engine's `/` `?` `:` line and its matches in the viewer's
        // bottom bar and text, as the file viewer does (#6673).
        crate::file_viewer::sync_engine_search(viewer);
        message = viewer.surface.vim_state.take_message();
        ex = viewer.surface.vim_state.take_pending_ex();
    }
    app.notify_engine_message(message);
    if esc_kept_the_unsaved_prompt {
        app.notify(
            "Unsaved prompt: save it (Ctrl-S) or close it without saving (Ctrl-Q); Esc does not close it",
        );
    }
    if let Some(cmd) = ex {
        closed |= run_editor_ex(app, &cmd).await;
    }
    if closed {
        app.prompt_creator_state.editing = false;
        app.prompt_creator_viewer = None;
        app.refresh_prompts().await;
    }

    true
}

/// Run a `:` command the engine leaves to the prompt editor (#6673): `:w`
/// saves, `:q` closes (refused with neovim's `E37` while the prompt has
/// unsaved changes; `:q!` closes anyway), `:wq` / `:x` save and close.
/// Anything else is `E492`. Returns whether the editor should close.
async fn run_editor_ex(app: &mut App, cmd: &str) -> bool {
    let dirty = app.prompt_creator_viewer.as_ref().is_some_and(|v| v.dirty);
    match cmd.trim() {
        "w" | "write" => {
            save_current_prompt(app).await;
            false
        }
        "wq" | "x" | "xit" => {
            save_current_prompt(app).await;
            // A failed save keeps the editor (and the work) open.
            !app.prompt_creator_viewer.as_ref().is_some_and(|v| v.dirty)
        }
        "q" | "quit" if dirty => {
            app.notify_error("E37: No write since last change (add ! to override)");
            false
        }
        "q" | "quit" | "q!" | "quit!" => true,
        other => {
            app.notify_error(format!("E492: Not an editor command: {other}"));
            false
        }
    }
}

/// Handle keys when the model dropdown is open.
fn handle_model_dropdown_key(app: &mut App, key: KeyEvent) -> bool {
    use crate::widget::model_dropdown::{
        ModelDropdownAction, handle_model_dropdown_key_with_providers,
    };
    let standard_editing = app.standard_editing();
    let Some(dropdown) = app.prompt_creator_state.model_dropdown.as_mut() else {
        return true;
    };
    // Prompt creator owns a fixed model catalog; retain its m-to-close shortcut.
    if !dropdown.filter_editing && is_plain(key) && key.code == KeyCode::Char('m') {
        dropdown.close();
        return true;
    }
    if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
        return true;
    }
    match handle_model_dropdown_key_with_providers(dropdown, &key, &[], &[], standard_editing) {
        ModelDropdownAction::Selected(model_id) => {
            app.prompt_creator_state.selected_model = Some(model_id);
            dropdown.close();
        }
        ModelDropdownAction::Dismissed => dropdown.close(),
        _ => {}
    }
    true
}

/// Close the prompt creator and restore the previous pane.
pub fn close_prompt_creator(app: &mut App) {
    let tab = &mut app.tabs[app.active_tab];
    let focused = tab.focused_pane;
    if let Some(pane) = tab.layout.find_pane_mut(focused) {
        if !matches!(pane, Pane::PromptCreator) {
            return;
        }
        if let Some(prev) = app.pre_prompt_creator_pane.take() {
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
    app.prompt_creator_state.editing = false;
    app.prompt_creator_viewer = None;
}

/// Paste `text` into the prompt editor at the cursor. `false` unless the
/// prompt creator pane is focused with its editor open: the prompt list takes
/// no paste. As in the file viewer, the engine's open `/` `?` `:` line takes
/// the first line, and a surface at rest in vim normal mode enters insert
/// mode first. A paste that changed the text leaves the prompt unsaved
/// (#1380).
pub fn try_paste_text_prompt_editor(app: &mut App, text: &str) -> bool {
    if app.focused_prompt_editor_surface().is_none() {
        return false;
    }
    let Some(viewer) = app.prompt_creator_viewer.as_mut() else {
        return false;
    };
    let surface = &mut viewer.surface;
    if crate::vim_textarea::paste_into_cmdline(&mut surface.textarea, &mut surface.vim_state, text)
    {
        crate::file_viewer::sync_engine_search(viewer);
        return true;
    }
    let before = viewer.surface.content();
    viewer.surface.insert_pasted_text(text);
    if viewer.surface.content() != before {
        viewer.mark_dirty();
    }
    true
}

/// Paste the system clipboard into the prompt editor (the paste key), in
/// Standard editing only. In vim mode the answer is `false` and the key goes
/// on to the editor, where insert mode's `CTRL-V` is the engine's literal
/// insert (#1380).
pub fn try_paste_clipboard_prompt_editor(app: &mut App) -> bool {
    if !app.standard_editing() || app.focused_prompt_editor_surface().is_none() {
        return false;
    }
    let paste_dir = app.paste_dir.clone();
    match (app.clipboard_reader)(&paste_dir) {
        crate::clipboard::ClipboardContent::Text(text) => {
            try_paste_text_prompt_editor(app, &text);
        }
        crate::clipboard::ClipboardContent::Image { .. } => {
            app.notify("Image paste isn't supported in the prompt editor");
        }
        crate::clipboard::ClipboardContent::Empty => app.notify("Clipboard empty"),
    }
    true
}

/// Open a prompt in the editor (`GetPromptFile`). `path` is the display
/// path; the prompt is read and saved by `name`.
async fn open_prompt_editor(app: &mut App, name: &str, path: &std::path::Path) {
    match app.client.get_prompt_file(name).await {
        Ok(prompt) => {
            let viewer = FileViewerState::new(path.to_path_buf(), prompt.content);
            app.prompt_creator_viewer = Some(viewer);
            app.prompt_creator_state.editing = true;
        }
        Err(e) => {
            app.notify_error(format!("Failed to open prompt: {e}"));
        }
    }
}

/// Save the current prompt through the daemon (`PutPromptFile`, atomic).
async fn save_current_prompt(app: &mut App) {
    let (content, path) = if let Some(ref viewer) = app.prompt_creator_viewer {
        (viewer.surface.content(), viewer.file_path.clone())
    } else {
        return;
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        app.notify_error(format!("Save failed: no prompt name in {}", path.display()));
        return;
    };
    let name = name.to_string();

    match app.client.put_prompt_file(&name, &content, false).await {
        Ok(_) => {
            if let Some(ref mut viewer) = app.prompt_creator_viewer {
                viewer.dirty = false;
            }
            let display = path.display();
            app.notify_success(format!("Saved: {display}"));
            app.refresh_prompts().await;
        }
        Err(e) => {
            app.notify_error(format!("Save failed: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::DaemonClient;
    use crate::types::PopupMode;
    use rsi_tui_base::textarea_cursor::CursorPos;
    use std::path::PathBuf;

    #[tokio::test]
    async fn model_dropdown_prompt_creator_search_selects_and_captures_m() {
        let mut app = App::new(DaemonClient::new(PathBuf::from("/tmp/test.sock")));
        app.prompt_creator_state.model_dropdown = Some(crate::types::ModelDropdownState::new(
            rsi_common::types::SessionProvider::Claude,
            vec![
                ("first".into(), "First".into()),
                ("model-2".into(), "Model Two".into()),
            ],
            None,
        ));
        for c in "/model-2".chars() {
            assert!(
                handle_prompt_creator_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
                )
                .await
            );
        }
        let dropdown = app.prompt_creator_state.model_dropdown.as_ref().unwrap();
        assert!(dropdown.open);
        assert_eq!(dropdown.filter_query, "model-2");
        assert_eq!(dropdown.selected_index, 1);
        handle_prompt_creator_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await;
        assert_eq!(
            app.prompt_creator_state.selected_model.as_deref(),
            Some("model-2")
        );
        assert!(
            !app.prompt_creator_state
                .model_dropdown
                .as_ref()
                .unwrap()
                .open
        );
    }

    #[tokio::test]
    async fn plain_enter_inserts_newline_in_prompt_editor_with_submit_setting() {
        let mut app = App::new(DaemonClient::new(PathBuf::from("/tmp/test.sock")));
        app.settings.submit_on_enter = true;
        app.prompt_creator_state.editing = true;
        let mut viewer =
            FileViewerState::new(PathBuf::from("/tmp/prompt-enter.md"), "first".into());
        viewer.surface.mode = PopupMode::Insert;
        viewer
            .surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::End);
        app.prompt_creator_viewer = Some(viewer);

        assert!(
            handle_editor_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await
        );
        let Some(viewer) = app.prompt_creator_viewer.as_ref() else {
            panic!("prompt editor")
        };
        assert_eq!(viewer.surface.content(), "first\n");
        assert!(viewer.dirty);
    }

    fn prompt(name: &str) -> crate::types::PromptMeta {
        crate::types::PromptMeta {
            filename: name.to_string(),
            first_line: String::new(),
            modified_at: std::time::UNIX_EPOCH,
            size_bytes: 0,
            path: PathBuf::from(format!("/tmp/prompts/{name}")),
        }
    }

    async fn step(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        crate::event::step_once(app, KeyEvent::new(code, modifiers)).await;
    }

    async fn prompt_list_of_two_on_a_stub_daemon() -> (App, crate::stub_daemon::StubDaemon) {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let stub = crate::stub_daemon::StubDaemon::start().await;
        app.client = stub.client();
        app.client
            .connect()
            .await
            .expect("the app connects to the stub daemon");
        crate::action_handler::dispatch_lc_action(
            &mut app,
            crate::modalkit_types::LcAction::OpenPromptCreator,
        )
        .await;
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "the prompt creator is the focused pane"
        );
        app.prompt_creator_state.prompts = vec![prompt("one.md"), prompt("two.md")];
        app.prompt_creator_state.selected_index = 0;
        (app, stub)
    }

    fn deletes_sent(stub: &crate::stub_daemon::StubDaemon) -> usize {
        stub.call_count(rsi_common::prompt_files::METHOD_DELETE)
    }

    fn dropdown_open(app: &App) -> bool {
        app.prompt_creator_state
            .model_dropdown
            .as_ref()
            .is_some_and(|dropdown| dropdown.open)
    }

    const CHORDS: [(&str, KeyModifiers); 2] =
        [("Ctrl", KeyModifiers::CONTROL), ("Alt", KeyModifiers::ALT)];

    #[tokio::test]
    async fn in_the_prompt_list_a_control_or_alt_chord_of_d_deletes_nothing_and_plain_d_sends_the_delete()
     {
        let (mut app, stub) = prompt_list_of_two_on_a_stub_daemon().await;
        for (name, modifiers) in CHORDS {
            step(&mut app, KeyCode::Char('d'), modifiers).await;
            assert_eq!(
                deletes_sent(&stub),
                0,
                "{name}-D in the prompt list sends no delete to the daemon"
            );
            assert_eq!(
                app.prompt_creator_state.prompts.len(),
                2,
                "{name}-D: the list is as it was"
            );
        }
        step(&mut app, KeyCode::Char('d'), KeyModifiers::NONE).await;
        let sent = stub.calls_to(rsi_common::prompt_files::METHOD_DELETE);
        assert_eq!(sent.len(), 1, "plain d sends one delete, as before");
        assert_eq!(
            sent[0].params.get("name").and_then(|name| name.as_str()),
            Some("one.md"),
            "for the selected prompt"
        );
    }

    #[tokio::test]
    async fn in_the_prompt_list_a_control_or_alt_chord_of_j_k_m_or_q_does_nothing_and_the_plain_letters_act_as_before()
     {
        let (mut app, _stub) = prompt_list_of_two_on_a_stub_daemon().await;
        for (name, modifiers) in CHORDS {
            step(&mut app, KeyCode::Char('j'), modifiers).await;
            assert_eq!(
                app.prompt_creator_state.selected_index, 0,
                "{name}-J does not move the selection"
            );
            step(&mut app, KeyCode::Char('m'), modifiers).await;
            assert!(
                !dropdown_open(&app),
                "{name}-M does not open the model dropdown"
            );
            step(&mut app, KeyCode::Char('q'), modifiers).await;
            assert!(
                matches!(app.focused_pane(), Some(Pane::PromptCreator)),
                "{name}-Q does not close the prompt creator"
            );
        }
        step(&mut app, KeyCode::Char('j'), KeyModifiers::NONE).await;
        assert_eq!(
            app.prompt_creator_state.selected_index, 1,
            "plain j selects the next prompt"
        );
        for (name, modifiers) in CHORDS {
            step(&mut app, KeyCode::Char('k'), modifiers).await;
            assert_eq!(
                app.prompt_creator_state.selected_index, 1,
                "{name}-K does not move the selection"
            );
        }
        step(&mut app, KeyCode::Char('k'), KeyModifiers::NONE).await;
        assert_eq!(
            app.prompt_creator_state.selected_index, 0,
            "plain k selects the previous prompt"
        );
        step(&mut app, KeyCode::Down, KeyModifiers::NONE).await;
        assert_eq!(
            app.prompt_creator_state.selected_index, 1,
            "Down still selects the next prompt"
        );

        step(&mut app, KeyCode::Char('m'), KeyModifiers::NONE).await;
        assert!(dropdown_open(&app), "plain m opens the model dropdown");
        for (name, modifiers) in CHORDS {
            step(&mut app, KeyCode::Char('m'), modifiers).await;
            assert!(
                dropdown_open(&app),
                "{name}-M does not close the open model dropdown"
            );
        }
        step(&mut app, KeyCode::Char('m'), KeyModifiers::NONE).await;
        assert!(!dropdown_open(&app), "plain m closes it, as before");

        step(&mut app, KeyCode::Char('q'), KeyModifiers::NONE).await;
        assert!(
            matches!(app.focused_pane(), Some(Pane::SessionList { .. })),
            "plain q closes the prompt creator and gives the session list back"
        );
    }

    fn unsaved_prompt_at_rest_in_the_focused_creator() -> App {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        *app.focused_pane_mut().expect("focused pane") = Pane::PromptCreator;
        let mut viewer = FileViewerState::new(PathBuf::from("/tmp/prompts/one.md"), "abc".into());
        viewer.dirty = true;
        app.prompt_creator_viewer = Some(viewer);
        app.prompt_creator_state.editing = true;
        assert!(app.prompt_editor_holds_unsaved_work());
        app
    }

    #[tokio::test]
    async fn alt_q_at_rest_over_an_unsaved_prompt_closes_nothing_and_plain_q_closes_as_before() {
        let mut app = unsaved_prompt_at_rest_in_the_focused_creator();
        step(&mut app, KeyCode::Char('q'), KeyModifiers::ALT).await;
        assert!(
            app.prompt_creator_state.editing && app.prompt_editor_holds_unsaved_work(),
            "Alt-q at rest does not close the prompt editor: the unsaved prompt is kept"
        );
        let Some(viewer) = app.prompt_creator_viewer.as_ref() else {
            panic!("the prompt editor holds a viewer")
        };
        assert_eq!(
            (viewer.surface.content().as_str(), viewer.surface.mode),
            ("abc", PopupMode::Normal),
            "and neither the text nor the mode changed"
        );
        step(&mut app, KeyCode::Char('q'), KeyModifiers::NONE).await;
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "plain q at rest closes the prompt editor, as before"
        );
    }

    #[tokio::test]
    async fn ctrl_q_at_rest_over_an_unsaved_prompt_closes_the_prompt_editor_as_before() {
        let mut app = unsaved_prompt_at_rest_in_the_focused_creator();
        step(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL).await;
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "Ctrl-Q at rest closes the prompt editor with no question"
        );
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "and the pane shows the prompt list"
        );
    }
}
