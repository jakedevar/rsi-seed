//! Key handling for the per-session file viewer/editor.
//!
//! Includes search (/, ?, n, N, *, #), code folding (za, zo, zc, zM, zR),
//! cursor-fold interaction logic, command mode (:w, :wq, :q, :q!, :e!, :{n}),
//! bracket auto-pairing, and markdown preview toggle.

use crate::file_viewer_commands::{FileViewerCommand, parse_file_command};
use crate::input_surface::{self, InputAction, InputSurfaceConfig};
use crate::types::{FileViewerState, FoldState, Pane, PopupMode};
use crate::vim_textarea::{self, FileEditorCtx};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_tui_base::textarea_cursor::CursorPos;
use uuid::Uuid;

/// Activate a path already read from disk. All viewer entry points share this
/// cache transition so a dirty draft and the newly observed disk text coexist.
pub(crate) fn activate_cached_viewer(
    state: &mut crate::types::SessionState,
    path: std::path::PathBuf,
    content: String,
) -> bool {
    if let Some(existing) = state.file_viewer.take() {
        state
            .file_viewer_cache
            .insert(existing.file_path.clone(), existing);
    }
    let viewer = match state.file_viewer_cache.remove(&path) {
        Some(cached) if cached.disk_content == content => cached,
        Some(mut cached) if cached.dirty => {
            cached.external_conflict = Some(content);
            cached
        }
        _ => FileViewerState::new(path, content),
    };
    let conflict = viewer.external_conflict.is_some();
    state.file_viewer = Some(viewer);
    state.clear_next_render = true;
    conflict
}

/// Open `path` in the file viewer for `session_id`. Reuses the existing
/// `file_viewer_cache: HashMap<PathBuf, FileViewerState>` so revisiting a path
/// preserves cursor position / fold state. Mirrors the canonical pattern at
/// `crates/rsi/src/overlay/file_explorer.rs:410-432`.
///
/// Detects external file changes by comparing fresh disk content to the
/// cached viewer's `disk_content` snapshot. On conflict with unsaved edits,
/// the draft is preserved and `external_conflict` is set for explicit
/// resolution (`:e!` to reload, `:w!` to overwrite). A clean cached viewer
/// is silently reloaded from disk.
///
/// Used by `LcAction::OpenRecentFileN` (`gf<num>`) to open recent files
/// from the bottom-strip queue zone. No-op (with a notification) if the file
/// cannot be read from disk.
pub fn open_path_in_session(app: &mut crate::app::App, session_id: Uuid, path: std::path::PathBuf) {
    let path_display = path.display().to_string();
    let content = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            app.notify_error(format!("open {path_display} failed: {e}"));
            return;
        }
    };

    let conflict_detected = {
        let state = match app.sessions.get_mut(&session_id) {
            Some(s) => s,
            None => return,
        };

        activate_cached_viewer(state, path, content)
    };

    if conflict_detected {
        app.notify_error(format!(
            "External change detected: {path_display} (use :e! to reload or :w! to overwrite)"
        ));
    }
}

/// Save the file viewer's content to disk. Shared by Ctrl+S and :w/:w! commands.
///
/// When `force` is false, the save is fenced against observed disk content:
/// the current disk content is read and compared to `disk_content` (the
/// snapshot from the last load or save). If they differ, the save is refused
/// and `external_conflict` is set so the user can resolve explicitly.
///
/// When `force` is true (e.g. `:w!`), the fence is skipped and the buffer is
/// written unconditionally, overwriting any external changes.
///
/// After a successful write, `disk_content` is updated to the saved content
/// and `external_conflict` is cleared.
///
/// Race reasoning: the read-compare-write sequence has an inherent TOCTOU
/// window between the disk read and the write. Full atomicity would require
/// OS-level file locking (out of scope). The fence catches the common case
/// where an external edit happened before the save was initiated. A same-
/// content metadata-only change (e.g. touch) does not trigger a conflict
/// because we compare content, not timestamps. A deleted-then-recreated file
/// is detected as a content change if the new content differs. If the file
/// was deleted and not recreated, the write proceeds (creating a new file),
/// which is the expected behavior for a user-initiated save.
fn save_file(app: &mut crate::app::App, session_id: Uuid, force: bool) -> bool {
    let (content, path, disk_snapshot) = {
        let s = app.sessions.get(&session_id).unwrap();
        let v = s.file_viewer.as_ref().unwrap();
        (
            v.surface.content(),
            v.file_path.clone(),
            v.disk_content.clone(),
        )
    };

    // Fence: unless forced, refuse to overwrite if the disk changed since
    // the viewer was last loaded or saved.
    if !force {
        match std::fs::read_to_string(&path) {
            Ok(current_disk) => {
                if current_disk != disk_snapshot {
                    // Disk changed externally since last load/save.
                    if current_disk == content {
                        // The buffer matches the external content — no data
                        // loss risk. Update the snapshot and clear dirty
                        // without a redundant write.
                        if let Some(s) = app.sessions.get_mut(&session_id)
                            && let Some(v) = s.file_viewer.as_mut()
                        {
                            v.dirty = false;
                            v.disk_content = current_disk;
                            v.external_conflict = None;
                        }
                        let display_path = path.display().to_string();
                        app.notify_success(format!("Already up to date: {display_path}"));
                        return true;
                    }
                    // Real conflict: external content differs from both the
                    // snapshot and the buffer. Refuse and surface the conflict.
                    if let Some(s) = app.sessions.get_mut(&session_id)
                        && let Some(v) = s.file_viewer.as_mut()
                    {
                        v.external_conflict = Some(current_disk);
                    }
                    let display_path = path.display().to_string();
                    app.notify_error(format!(
                        "Save refused — file changed on disk: {display_path} (use :w! to overwrite or :e! to reload)"
                    ));
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // File was deleted; the write will create it — proceed.
            }
            Err(_) => {
                // File exists but is unreadable (permissions, non-UTF-8,
                // etc.). The write would succeed and destroy the external
                // content without us having verified the snapshot. Refuse.
                if let Some(s) = app.sessions.get_mut(&session_id)
                    && let Some(v) = s.file_viewer.as_mut()
                {
                    v.external_conflict = Some(String::from("<unreadable>"));
                }
                let display_path = path.display().to_string();
                app.notify_error(format!(
                    "Save refused — cannot verify file state: {display_path} (use :w! to overwrite or :e! to reload)"
                ));
                return false;
            }
        }
    }

    match write_viewer_file(&path, &content) {
        Ok(()) => {
            let display_path = path.display().to_string();
            // Recompute git gutter after save, update disk snapshot, clear conflict
            if let Some(s) = app.sessions.get_mut(&session_id)
                && let Some(v) = s.file_viewer.as_mut()
            {
                v.dirty = false;
                v.disk_content = content;
                v.external_conflict = None;
                let line_count = v.surface.textarea.lines().len();
                v.git_gutter.line_states =
                    crate::git_gutter::compute_git_gutter(&v.file_path, line_count);
            }
            app.notify_success(format!("Saved: {display_path}"));
            true
        }
        Err(e) => {
            let display_path = path.display().to_string();
            app.notify_error(format!("Save failed: {display_path}: {e}"));
            false
        }
    }
}

/// Write the viewer's buffer to `path`. A path that is, lies inside or holds
/// property of the old harness is refused with `PermissionDenied` and nothing
/// is written.
fn write_viewer_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    rsi_common::identity::check_not_old_harness(path)
        .map_err(|refusal| std::io::Error::new(std::io::ErrorKind::PermissionDenied, refusal))?;
    std::fs::write(path, content)
}

/// Close the file viewer, caching it for later restoration. An open file
/// explorer drawer takes keyboard focus back.
fn close_viewer(app: &mut crate::app::App, session_id: Uuid) {
    if let Some(state) = app.sessions.get_mut(&session_id) {
        if let Some(mut viewer) = state.file_viewer.take() {
            // A macro the viewer was replaying ends with it (#6585 S11).
            viewer.surface.vim_state.macros.end_run();
            state
                .file_viewer_cache
                .insert(viewer.file_path.clone(), viewer);
        }
        state.clear_next_render = true;
    }
    crate::overlay::file_explorer::on_viewer_closed(app);
}

/// Session whose file viewer receives keys and pastes: the focused detail
/// pane's session, or the session selected in the focused list.
pub(crate) fn active_viewer_session(app: &crate::app::App) -> Option<Uuid> {
    let session_id = match app.focused_pane()? {
        Pane::SessionDetail { session_id } => *session_id,
        Pane::SessionList {
            selected_session: Some(id),
            ..
        } => *id,
        _ => return None,
    };
    app.sessions
        .get(&session_id)?
        .file_viewer
        .as_ref()
        .map(|_| session_id)
}

/// Paste text into the visible file viewer (entering insert mode), so a
/// paste lands in the file being edited rather than a hidden input bar.
/// Returns false when no viewer is showing. Read-only markdown preview
/// swallows the paste.
pub fn try_paste_text_file_viewer(app: &mut crate::app::App, text: &str) -> bool {
    let Some(session_id) = active_viewer_session(app) else {
        return false;
    };
    let Some(viewer) = app
        .sessions
        .get_mut(&session_id)
        .and_then(|state| state.file_viewer.as_mut())
    else {
        return false;
    };
    if viewer.markdown_preview && viewer.is_markdown() {
        return true;
    }
    // The engine's `/` or `:` line takes the first line only (#6585 S8).
    let surface = &mut viewer.surface;
    if vim_textarea::paste_into_cmdline(&mut surface.textarea, &mut surface.vim_state, text) {
        sync_engine_search(viewer);
        return true;
    }
    let before = viewer.surface.content();
    viewer.surface.insert_pasted_text(text);
    if viewer.surface.content() != before {
        viewer.mark_dirty();
        recompute_folds_from_content(viewer);
    }
    true
}

/// Paste the system clipboard into the visible file viewer (Ctrl+V path).
pub fn try_paste_clipboard_file_viewer(app: &mut crate::app::App) -> bool {
    if active_viewer_session(app).is_none() {
        return false;
    }
    let paste_dir = app.paste_dir.clone();
    match (app.clipboard_reader)(&paste_dir) {
        crate::clipboard::ClipboardContent::Text(text) => {
            try_paste_text_file_viewer(app, &text);
        }
        crate::clipboard::ClipboardContent::Image { .. } => {
            app.notify("Image paste isn't supported in the file viewer");
        }
        crate::clipboard::ClipboardContent::Empty => app.notify("Clipboard empty"),
    }
    true
}

/// The macro state of the viewer that gets keys.
fn viewer_macros(app: &mut crate::app::App) -> Option<&mut crate::vim_textarea::MacroState> {
    let session_id = active_viewer_session(app)?;
    let viewer = app.sessions.get_mut(&session_id)?.file_viewer.as_mut()?;
    Some(&mut viewer.surface.vim_state.macros)
}

/// Handle a key event when the file viewer is active.
/// Returns true if the key was consumed (caller should skip normal dispatch).
///
/// A macro the key starts (`@a`, #6585 S11) replays here, each key through
/// this whole handler as if typed (auto-pair, folds and the leader keys
/// included), until it ends, fails, or closes the viewer.
pub fn handle_file_viewer_key(app: &mut crate::app::App, key: KeyEvent) -> bool {
    let handled = handle_file_viewer_key_once(app, key);
    if viewer_macros(app).is_some_and(|m| m.running()) {
        return handled;
    }
    while let Some(next) = viewer_macros(app).and_then(|m| m.next_key()) {
        handle_file_viewer_key_once(app, next);
    }
    if let Some(message) = viewer_macros(app).and_then(|m| m.end_run()) {
        app.notify(message);
    }
    handled
}

fn handle_file_viewer_key_once(app: &mut crate::app::App, key: KeyEvent) -> bool {
    // The viewer follows the operator's live editing mode on every key (#1628).
    let standard = app.standard_editing();
    // Relevant when focused pane is SessionDetail or SessionList with a file viewer open
    let (session_id, on_session_list) = match app.focused_pane() {
        Some(Pane::SessionDetail { session_id }) => (*session_id, false),
        Some(Pane::SessionList {
            selected_session: Some(id),
            ..
        }) => (*id, true),
        _ => return false,
    };

    let state = match app.sessions.get_mut(&session_id) {
        Some(s) => s,
        None => return false,
    };

    let viewer = match state.file_viewer.as_mut() {
        Some(v) => v,
        None => return false,
    };

    // --- Ctrl+S: save file ---
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
        // Drop borrow before calling save_file
        save_file(app, session_id, false);
        return true;
    }

    // --- The engine's `/`, `?` or `:` line takes every key (#6585 S8) ---
    if viewer.surface.vim_state.cmdline.is_some() {
        let content_before = viewer.surface.content();
        crate::vim_textarea::handle_vim_normal(
            &mut viewer.surface.textarea,
            &mut viewer.surface.vim_state,
            key,
            None,
        );
        after_engine_key(app, session_id, &content_before, true);
        return true;
    }

    // --- Standard editing: one non-modal path, no Normal mode (#1628) ---
    if standard {
        return handle_standard_viewer_key(app, session_id, key);
    }

    // --- Space+key (normal mode): leader sequences ---
    // A half-typed command (`f`, `r`, `d`, `m`) takes the next key, even
    // Space, `z` or `q` (#6585 S11).
    let awaits_key = viewer.surface.vim_state.awaits_key();
    if viewer.surface.mode == PopupMode::Normal && !awaits_key {
        if viewer.pending_leader {
            viewer.pending_leader = false;
            if key.code == KeyCode::Char('q') {
                // Close file viewer — cache it to preserve undo/redo history
                close_viewer(app, session_id);
                return true;
            }
            if key.code == KeyCode::Char('m') {
                // Toggle markdown preview (only for .md files)
                if let Some(s) = app.sessions.get_mut(&session_id) {
                    if let Some(v) = s.file_viewer.as_mut() {
                        if v.is_markdown() {
                            v.markdown_preview = !v.markdown_preview;
                            v.markdown_cache = None; // invalidate cache
                        }
                    }
                }
                return true;
            }
            if key.code == KeyCode::Char(' ') {
                // Space+Space → open telescope file picker
                crate::overlay::telescope::open_telescope(app);
                return true;
            }
            if key.code == KeyCode::Char('e') {
                // Space+e → toggle the file explorer drawer beside the viewer
                crate::overlay::file_explorer::toggle_from_viewer(app);
                return true;
            }
            // Space was consumed but second key wasn't recognized — fall through to InputSurface
        } else if key.code == KeyCode::Char(' ') {
            viewer.pending_leader = true;
            return true;
        }

        // --- z-prefix fold commands ---
        if viewer.pending_z {
            viewer.pending_z = false;
            match key.code {
                KeyCode::Char('a') => {
                    toggle_fold_at_cursor(viewer);
                    return true;
                }
                KeyCode::Char('o') => {
                    set_fold_at_cursor(viewer, false);
                    return true;
                }
                KeyCode::Char('c') => {
                    set_fold_at_cursor(viewer, true);
                    return true;
                }
                KeyCode::Char('M') => {
                    fold_all(viewer);
                    return true;
                }
                KeyCode::Char('R') => {
                    unfold_all(viewer);
                    return true;
                }
                _ => {
                    // Absorb unknown z-sequences
                    return true;
                }
            }
        }
        if key.code == KeyCode::Char('z') {
            viewer.pending_z = true;
            return true;
        }

        if handle_viewer_scroll_key(viewer, key) {
            return true;
        }

        // --- Markdown preview mode: block editing keys ---
        if viewer.markdown_preview && viewer.is_markdown() {
            match key.code {
                // Allow navigation-related keys
                KeyCode::Char(
                    'j' | 'k' | 'g' | 'G' | '/' | '?' | 'n' | 'N' | '*' | '#' | ':' | 'z',
                )
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown => {
                    // Fall through to normal handling below
                }
                KeyCode::Esc => {} // Allow Esc
                // Block everything else in preview mode
                _ => return true,
            }
        }
    }

    // --- Backspace (normal mode): close viewer or pass through ---
    if viewer.surface.mode == PopupMode::Normal && key.code == KeyCode::Backspace && !awaits_key {
        if on_session_list {
            // On SessionList, close the viewer directly (BackToList is a no-op here)
            close_viewer(app, session_id);
            return true;
        }
        // On SessionDetail, pass through to trigger BackToList navigation
        return false;
    }

    // --- Delegate to InputSurface ---
    // For normal mode, we intercept to provide FileEditorCtx for auto-indent on o/O.
    // For insert mode, we delegate directly to input_surface::handle_key.
    let content_before = viewer.surface.content();

    if viewer.surface.mode == PopupMode::Normal {
        // Ctrl+Enter — ignore in file viewer context
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Enter {
            return true;
        }

        // q in normal mode closes the viewer; Ctrl-Q is blockwise visual mode
        // (#6585 S12).
        if key.code == KeyCode::Char('q') && key.modifiers.is_empty() && !awaits_key {
            close_viewer(app, session_id);
            return true;
        }

        // Build FileEditorCtx snapshot for auto-indent
        let row_before = viewer.surface.textarea.cursor_pos().0;
        let lines_snapshot: Vec<String> = viewer.surface.textarea.lines().to_vec();
        let ctx = FileEditorCtx {
            indent_style: viewer.indent_style,
            lines: &lines_snapshot,
            wrap_width: Some(viewer.surface.wrap_width.get()),
            caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::FileViewer,
            ),
        };
        let action = crate::vim_textarea::handle_vim_normal(
            &mut viewer.surface.textarea,
            &mut viewer.surface.vim_state,
            key,
            Some(&ctx),
        );
        // The one command after insert-mode `CTRL-O` (#6585 S10).
        if input_surface::after_ctrl_o_command(&mut viewer.surface, action) {
            if viewer.surface.content() != content_before {
                viewer.mark_dirty();
                recompute_folds_from_content(viewer);
            }
            return true;
        }

        match action {
            crate::vim_textarea::VimAction::EnteredInsert => {
                viewer.surface.mode = PopupMode::Insert;
                viewer.surface.vim_state.begin_insert();
                // Check dirty after o/O (content changed by newline + indent)
                if viewer.surface.content() != content_before {
                    viewer.mark_dirty();
                    recompute_folds_from_content(viewer);
                }
            }
            crate::vim_textarea::VimAction::Consumed => {
                // A search opens the fold its match is in; other vertical
                // movement skips over folded ranges.
                let searched = matches!(key.code, KeyCode::Char('n' | 'N' | '*' | '#'))
                    && key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
                let row_after = viewer.surface.textarea.cursor_pos().0;
                if !searched && row_after != row_before && !viewer.folds.folded_ranges.is_empty() {
                    let forward = row_after > row_before;
                    skip_folded_cursor(viewer, forward);
                    ensure_cursor_visible(viewer);
                }
                after_engine_key(app, session_id, &content_before, searched);
            }
            crate::vim_textarea::VimAction::Unhandled => {
                // Swallow unhandled keys in file viewer
            }
        }
    } else {
        // Insert mode

        // --- Auto-pair: intercept bracket keys before delegation ---
        // Not for the key after `CTRL-R` / `CTRL-Q`, nor in Replace mode.
        let engine_key = crate::vim_textarea::insert_pending(&viewer.surface.vim_state)
            || crate::vim_textarea::in_replace_mode(&viewer.surface.vim_state);
        if viewer.auto_pair && !engine_key {
            // The pair is typed text of the insert session's undo step.
            let cursor = viewer.surface.textarea.cursor_pos();
            viewer
                .surface
                .vim_state
                .undo
                .before_insert_key(&viewer.surface.textarea);
            let paired = handle_auto_pair(viewer, key);
            viewer
                .surface
                .vim_state
                .undo
                .after_insert_key(&viewer.surface.textarea, cursor);
            if let Some(_consumed) = paired {
                if viewer.surface.content() != content_before {
                    viewer.mark_dirty();
                    recompute_folds_from_content(viewer);
                }
                return true;
            }
        }

        // Delegate to input_surface
        let config = InputSurfaceConfig {
            pass_through_unhandled: false,
            available_commands: &[],
            working_dir: None,
            // This surface edits a document; Enter is always a line break.
            submit_on_enter: false,
            standard_editing: false,
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::FileViewer,
            ),
        };
        // The viewer replays macros through its own handler.
        let action = input_surface::handle_key_once(&mut viewer.surface, key, &config);

        match action {
            InputAction::Consumed => {
                if viewer.surface.content() != content_before {
                    viewer.mark_dirty();
                    recompute_folds_from_content(viewer);
                }
            }
            InputAction::Close => {
                // Should not happen in insert mode
            }
            InputAction::Submit(_) => {
                // Ctrl+Enter — ignore
            }
            InputAction::Passthrough(_) => {
                // Should not happen
            }
            InputAction::CompileDecision { .. } => {
                // File viewer doesn't support prompt compilation
            }
        }
    }

    true
}

/// Standard (non-modal) editing in the file viewer (#1628). Every key edits
/// like an ordinary editor; Ctrl-S saves (handled before), Ctrl-F finds,
/// F3 / Shift-F3 step through matches, Alt-M toggles the Markdown preview,
/// PageUp / PageDown scroll and Esc / Ctrl-Q close. Folds and `:` commands
/// are Vim-mode features.
fn handle_standard_viewer_key(app: &mut crate::app::App, session_id: Uuid, key: KeyEvent) -> bool {
    let Some(viewer) = app
        .sessions
        .get_mut(&session_id)
        .and_then(|s| s.file_viewer.as_mut())
    else {
        return false;
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    let close = key.code == KeyCode::Char('q') && ctrl
        || (key.code == KeyCode::Esc
            && !viewer.surface.textarea.is_selecting()
            && !viewer.surface.suggestions_visible);
    if close {
        close_viewer(app, session_id);
        return true;
    }

    // Leave the surface in a state Standard expects even before it edits.
    crate::input_surface::enter_standard(&mut viewer.surface);

    // Ctrl-F finds text as typed; F3 / Shift-F3 step through the matches,
    // through the vim engine's search (#6585 S8).
    if ctrl && !alt && key.code == KeyCode::Char('f') {
        vim_textarea::open_literal_search(&viewer.surface.textarea, &mut viewer.surface.vim_state);
        sync_engine_search(viewer);
        return true;
    }
    if key.code == KeyCode::F(3) {
        let content_before = viewer.surface.content();
        let surface = &mut viewer.surface;
        vim_textarea::search_again(&mut surface.textarea, &mut surface.vim_state, shift);
        after_engine_key(app, session_id, &content_before, true);
        return true;
    }
    if alt && key.code == KeyCode::Char('m') {
        if viewer.is_markdown() {
            viewer.markdown_preview = !viewer.markdown_preview;
            viewer.markdown_cache = None;
        }
        return true;
    }

    let preview = viewer.markdown_preview && viewer.is_markdown();
    match key.code {
        KeyCode::PageDown => {
            scroll_viewer_by_page(viewer, page_step(viewer, false), true, preview);
            return true;
        }
        KeyCode::PageUp => {
            scroll_viewer_by_page(viewer, page_step(viewer, false), false, preview);
            return true;
        }
        _ => {}
    }
    if preview {
        // The rendered preview is read-only: arrows scroll it.
        match key.code {
            KeyCode::Down => scroll_preview(viewer, 1),
            KeyCode::Up => scroll_preview(viewer, -1),
            _ => {}
        }
        return true;
    }

    let content_before = viewer.surface.content();
    if viewer.auto_pair && !ctrl && !alt && handle_auto_pair(viewer, key).is_some() {
        if viewer.surface.content() != content_before {
            viewer.mark_dirty();
            recompute_folds_from_content(viewer);
        }
        return true;
    }

    let config = InputSurfaceConfig {
        pass_through_unhandled: false,
        available_commands: &[],
        working_dir: None,
        // This surface edits a document; Enter is always a line break.
        submit_on_enter: false,
        standard_editing: true,
        vim_caps: crate::vim_textarea::VimCaps::for_surface(
            crate::vim_textarea::VimSurface::FileViewer,
        ),
    };
    let _ = input_surface::handle_key(&mut viewer.surface, key, &config);
    if viewer.surface.content() != content_before {
        viewer.mark_dirty();
        recompute_folds_from_content(viewer);
    }
    true
}

/// Execute a parsed file viewer command.
fn execute_file_command(app: &mut crate::app::App, session_id: Uuid, buffer: &str) {
    let cmd = parse_file_command(buffer);

    // Cancel command mode first
    if let Some(s) = app.sessions.get_mut(&session_id) {
        if let Some(v) = s.file_viewer.as_mut() {
            v.command.cancel();
        }
    }

    match cmd {
        FileViewerCommand::Save => {
            save_file(app, session_id, false);
        }
        FileViewerCommand::ForceSave => {
            save_file(app, session_id, true);
        }
        FileViewerCommand::SaveAndClose => {
            // A clean buffer can still fail to write (for example, if its
            // directory became read-only). Close only on an actual success.
            if save_file(app, session_id, false) {
                close_viewer(app, session_id);
            }
        }
        FileViewerCommand::Close => {
            let dirty = app
                .sessions
                .get(&session_id)
                .and_then(|s| s.file_viewer.as_ref())
                .map(|v| v.dirty)
                .unwrap_or(false);
            if dirty {
                app.notify_error("No write since last change (use :q! to override)".to_string());
            } else {
                close_viewer(app, session_id);
            }
        }
        FileViewerCommand::ForceClose => {
            close_viewer(app, session_id);
        }
        FileViewerCommand::Revert => {
            if let Some(s) = app.sessions.get_mut(&session_id) {
                if let Some(v) = s.file_viewer.as_mut() {
                    let path = v.file_path.clone();
                    match std::fs::read_to_string(&path) {
                        Ok(content) => {
                            let lines: Vec<String> = content.lines().map(str::to_string).collect();
                            let lines = if lines.is_empty() {
                                vec![String::new()]
                            } else {
                                lines
                            };
                            v.surface.textarea.select_all();
                            v.surface.textarea.cut();
                            v.surface.textarea.insert_str(&lines.join("\n"));
                            v.dirty = false;
                            v.content_version = v.content_version.wrapping_add(1);
                            v.markdown_cache = None;
                            v.disk_content = content.clone();
                            v.external_conflict = None;
                            let line_count = v.surface.textarea.lines().len();
                            v.git_gutter.line_states =
                                crate::git_gutter::compute_git_gutter(&v.file_path, line_count);
                            let display_path = path.display().to_string();
                            app.notify_success(format!("Reverted: {display_path}"));
                        }
                        Err(e) => {
                            let display_path = path.display().to_string();
                            app.notify_error(format!("Revert failed: {display_path}: {e}"));
                        }
                    }
                }
            }
        }
        FileViewerCommand::GoToLine(n) => {
            if let Some(s) = app.sessions.get_mut(&session_id) {
                if let Some(v) = s.file_viewer.as_mut() {
                    let total = v.surface.textarea.lines().len();
                    let target_row = n.saturating_sub(1).min(total.saturating_sub(1));
                    vim_textarea::move_cursor_to(&mut v.surface.textarea, target_row, 0);
                    ensure_cursor_visible(v);
                }
            }
        }
        FileViewerCommand::SetAutoPair(enabled) => {
            if let Some(s) = app.sessions.get_mut(&session_id) {
                if let Some(v) = s.file_viewer.as_mut() {
                    v.auto_pair = enabled;
                }
            }
            let label = if enabled { "on" } else { "off" };
            app.notify_success(format!("Auto-pair: {label}"));
        }
        FileViewerCommand::Unknown(s) => {
            if !s.is_empty() {
                app.notify_error(format!("Unknown command: :{s}"));
            }
        }
    }
}

// =============================================================================
// Bracket Auto-pairing
// =============================================================================

/// Returns `Some(true)` if auto-pair insert was performed.
/// Returns `Some(false)` if skip-over was performed.
/// Returns `None` if key was not an auto-pair key (caller falls through).
fn handle_auto_pair(viewer: &mut FileViewerState, key: KeyEvent) -> Option<bool> {
    use ratatui_textarea::CursorMove;

    let textarea = &mut viewer.surface.textarea;
    let (row, col) = textarea.cursor_pos();

    // `col` is a char index from the textarea cursor — peek by char position
    // rather than byte-slicing (which panics mid-char on multibyte lines).
    let next_char = textarea
        .lines()
        .get(row)
        .and_then(|line| line.chars().nth(col));

    match key.code {
        // Opening brackets: insert pair and step back
        KeyCode::Char(c @ ('{' | '(' | '[')) => {
            let close = match c {
                '{' => '}',
                '(' => ')',
                '[' => ']',
                _ => unreachable!(),
            };
            if next_char == Some(close) {
                return None;
            }
            let pair = format!("{c}{close}");
            textarea.insert_str(&pair);
            textarea.move_data_cursor(CursorMove::Back);
            // `.` replays the pair and the step back (#6585 S5).
            let state = &mut viewer.surface.vim_state;
            state.record_insert_replace(0, &pair);
            state.record_insert_move(CursorMove::Back);
            Some(true)
        }
        // Closing brackets: skip-over if already present
        KeyCode::Char(c @ ('}' | ')' | ']')) => {
            if next_char == Some(c) {
                textarea.move_data_cursor(CursorMove::Forward);
                viewer
                    .surface
                    .vim_state
                    .record_insert_move(CursorMove::Forward);
                return Some(false);
            }
            None
        }
        // Backspace: delete pair if cursor is between empty brackets
        KeyCode::Backspace => {
            let prev_char = if col > 0 {
                textarea
                    .lines()
                    .get(row)
                    .and_then(|line| line.chars().nth(col - 1))
            } else {
                None
            };
            let is_matching_close = match prev_char {
                Some('{') => next_char == Some('}'),
                Some('(') => next_char == Some(')'),
                Some('[') => next_char == Some(']'),
                _ => false,
            };
            if matches!(prev_char, Some('{' | '(' | '[')) && is_matching_close {
                textarea.delete_next_char();
                textarea.delete_char();
                let state = &mut viewer.surface.vim_state;
                state.record_insert_key(KeyEvent::from(KeyCode::Delete));
                state.record_insert_key(KeyEvent::from(KeyCode::Backspace));
                return Some(true);
            }
            None
        }
        _ => None,
    }
}

// =============================================================================
// Search (the vim engine's, #6585 S8)
// =============================================================================

/// Project the engine's search state into what the viewer draws: the `/`,
/// `?` or `:` line being typed and every match of the pattern 'incsearch' or
/// 'hlsearch' highlights, in character columns (fixes #6588).
pub(crate) fn sync_engine_search(viewer: &mut FileViewerState) {
    let line = viewer.surface.vim_state.cmdline.clone();
    viewer.search.input_active = false;
    viewer.command.cancel();
    let mut pattern = vim_textarea::hlsearch_pattern();
    if let Some(line) = &line {
        if let vim_textarea::CmdLineKind::Search { forward } = line.kind {
            viewer.search.input_active = true;
            viewer.search.forward = forward;
            viewer.search.input_buffer = line.text.clone();
            pattern = line.search_pattern();
        } else {
            viewer.command.active = true;
            viewer.command.buffer = line.text.clone();
            viewer.command.cursor = line
                .text
                .char_indices()
                .nth(line.cursor)
                .map_or(line.text.len(), |(i, _)| i);
        }
    }
    if pattern != viewer.search.pattern || viewer.search.version != viewer.content_version {
        viewer.search.matches = pattern.as_deref().map_or_else(Vec::new, |p| {
            vim_textarea::search_matches(viewer.surface.textarea.lines(), p)
        });
        viewer.search.pattern = pattern;
        viewer.search.version = viewer.content_version;
    }
    let cursor = viewer.surface.textarea.cursor_pos();
    viewer.search.current_match = viewer
        .search
        .matches
        .iter()
        .position(|&(row, col, _)| (row, col) >= cursor)
        .unwrap_or(0);
}

/// After a key the engine ran in the viewer: mark an edit dirty, open the
/// fold a search landed in, draw the engine's search state, show its
/// message and run a `:` command it left for the viewer (`:w`, `:q`, ...).
fn after_engine_key(
    app: &mut crate::app::App,
    session_id: Uuid,
    content_before: &str,
    searched: bool,
) {
    let Some(viewer) = app
        .sessions
        .get_mut(&session_id)
        .and_then(|s| s.file_viewer.as_mut())
    else {
        return;
    };
    if viewer.surface.content() != content_before {
        viewer.mark_dirty();
        recompute_folds_from_content(viewer);
    }
    if searched {
        let row = viewer.surface.textarea.cursor_pos().0;
        unfold_line(viewer, row);
        ensure_cursor_visible(viewer);
    }
    sync_engine_search(viewer);
    let message = viewer.surface.vim_state.take_message();
    let pending = viewer.surface.vim_state.take_pending_ex();
    match message {
        Some(m) if m.starts_with('E') => app.notify_error(m),
        Some(m) => app.notify(m),
        None => {}
    }
    if let Some(cmd) = pending {
        execute_file_command(app, session_id, &cmd);
    }
}

// =============================================================================
// Code Folding
// =============================================================================

/// Foldable tree-sitter node types.
const FOLDABLE_TYPES: &[&str] = &[
    // Rust
    "block",
    "declaration_list",
    "field_declaration_list",
    "enum_variant_list",
    "where_clause",
    // General (works for many languages)
    "body",
    "arguments",
    "parameters",
    "object",
    "array",
    "statement_block",
    // Comments
    "block_comment",
];

/// Recompute foldable_regions from the current tree-sitter parse tree.
pub fn recompute_foldable_regions(folds: &mut FoldState, tree: &tree_sitter::Tree) {
    let root = tree.root_node();
    let mut regions = Vec::new();
    collect_foldable_nodes(root, &mut regions);
    regions.sort_by_key(|&(start, _)| start);
    regions.dedup();
    folds.foldable_regions = regions;

    // Remove any folded_ranges that are no longer in foldable_regions
    folds
        .folded_ranges
        .retain(|r| folds.foldable_regions.contains(r));
}

fn collect_foldable_nodes(node: tree_sitter::Node, out: &mut Vec<(usize, usize)>) {
    let start = node.start_position().row;
    let end = node.end_position().row;
    if end > start && FOLDABLE_TYPES.contains(&node.kind()) {
        out.push((start, end));
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_foldable_nodes(child, out);
    }
}

/// Recompute fold regions from file content using tree-sitter parser.
fn recompute_folds_from_content(viewer: &mut FileViewerState) {
    let ext = viewer.language_ext.as_deref().unwrap_or("");
    let language = match ext {
        "rs" => Some(tree_sitter_rust::LANGUAGE),
        "py" | "pyi" => Some(tree_sitter_python::LANGUAGE),
        "js" | "jsx" | "mjs" | "cjs" => Some(tree_sitter_javascript::LANGUAGE),
        "ts" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
        "tsx" => Some(tree_sitter_typescript::LANGUAGE_TSX),
        "sh" | "bash" | "zsh" => Some(tree_sitter_bash::LANGUAGE),
        "json" | "jsonc" => Some(tree_sitter_json::LANGUAGE),
        "toml" => Some(tree_sitter_toml_ng::LANGUAGE),
        "yaml" | "yml" => Some(tree_sitter_yaml::LANGUAGE),
        "go" => Some(tree_sitter_go::LANGUAGE),
        "c" | "h" => Some(tree_sitter_c::LANGUAGE),
        "cpp" | "cc" | "cxx" | "hpp" | "hxx" => Some(tree_sitter_cpp::LANGUAGE),
        "md" | "markdown" => Some(tree_sitter_md::LANGUAGE),
        _ => None,
    };
    let Some(lang) = language else {
        return;
    };
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter::Language::from(lang))
        .is_err()
    {
        return;
    }
    let content = viewer.surface.textarea.lines().join("\n");
    if let Some(tree) = parser.parse(&content, None) {
        recompute_foldable_regions(&mut viewer.folds, &tree);
    }
}

/// Find the innermost foldable region whose start_line == cursor row.
fn fold_region_at_cursor(viewer: &FileViewerState) -> Option<(usize, usize)> {
    let (row, _) = viewer.surface.textarea.cursor_pos();
    viewer
        .folds
        .foldable_regions
        .iter()
        .filter(|&&(s, _)| s == row)
        .min_by_key(|&&(s, e)| e - s)
        .copied()
}

fn toggle_fold_at_cursor(viewer: &mut FileViewerState) {
    if let Some(region) = fold_region_at_cursor(viewer) {
        if viewer.folds.folded_ranges.contains(&region) {
            viewer.folds.folded_ranges.remove(&region);
        } else {
            viewer.folds.folded_ranges.insert(region);
        }
    }
}

fn set_fold_at_cursor(viewer: &mut FileViewerState, collapse: bool) {
    if let Some(region) = fold_region_at_cursor(viewer) {
        if collapse {
            viewer.folds.folded_ranges.insert(region);
        } else {
            viewer.folds.folded_ranges.remove(&region);
        }
    }
}

fn fold_all(viewer: &mut FileViewerState) {
    viewer.folds.folded_ranges = viewer.folds.foldable_regions.iter().copied().collect();
}

fn unfold_all(viewer: &mut FileViewerState) {
    viewer.folds.folded_ranges.clear();
}

/// Unfold any fold range that contains the given line as an interior line.
fn unfold_line(viewer: &mut FileViewerState, line: usize) {
    let to_remove: Vec<(usize, usize)> = viewer
        .folds
        .folded_ranges
        .iter()
        .filter(|&&(start, end)| line > start && line <= end)
        .copied()
        .collect();
    for r in to_remove {
        viewer.folds.folded_ranges.remove(&r);
    }
}

// =============================================================================
// Cursor-Fold Interaction
// =============================================================================

/// After any cursor movement, if the cursor landed inside a folded range,
/// skip it in the requested direction.
fn skip_folded_cursor(viewer: &mut FileViewerState, forward: bool) {
    loop {
        let (row, _) = viewer.surface.textarea.cursor_pos();
        let fold = viewer
            .folds
            .folded_ranges
            .iter()
            .find(|&&(start, end)| row > start && row <= end)
            .copied();
        let Some((start, end)) = fold else {
            break; // cursor is not inside a fold
        };
        if forward {
            let target = end + 1;
            let total = viewer.surface.textarea.lines().len();
            if target >= total {
                vim_textarea::move_cursor_to(&mut viewer.surface.textarea, start, 0);
            } else {
                vim_textarea::move_cursor_to(&mut viewer.surface.textarea, target, 0);
            }
        } else {
            vim_textarea::move_cursor_to(&mut viewer.surface.textarea, start, 0);
        }
    }
}

// =============================================================================
// Viewport Helpers
// =============================================================================

/// Returns true if `line` should be hidden because it falls inside a collapsed fold.
pub fn line_is_folded(folds: &FoldState, line: usize) -> bool {
    folds
        .folded_ranges
        .iter()
        .any(|&(start, end)| line > start && line <= end)
}

/// If `line` is the start of a collapsed fold, returns the number of hidden lines.
pub fn fold_summary_at(folds: &FoldState, line: usize) -> Option<usize> {
    folds
        .folded_ranges
        .iter()
        .find(|&&(start, _)| start == line)
        .map(|&(start, end)| end - start)
}

/// Ensure upward cursor jumps do not leave an obviously stale source viewport.
/// The renderer applies the final clamp because it knows wrapped visual rows.
fn ensure_cursor_visible(viewer: &mut FileViewerState) {
    let (cursor_row, _) = viewer.surface.textarea.cursor_pos();
    if cursor_row < viewer.viewport_top {
        viewer.viewport_top = cursor_row;
    }
    // Upper bound is handled by the renderer which knows actual viewport height.
}

fn page_step(viewer: &FileViewerState, half: bool) -> usize {
    let height = viewer.viewport_height.max(1);
    if half { (height / 2).max(1) } else { height }
}

fn handle_viewer_scroll_key(viewer: &mut FileViewerState, key: KeyEvent) -> bool {
    if viewer.surface.mode != PopupMode::Normal {
        return false;
    }

    let page_down = key.code == KeyCode::PageDown
        || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('f'));
    let page_up = key.code == KeyCode::PageUp
        || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('b'));
    let half_down = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('d');
    let half_up = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('u');

    let preview = viewer.markdown_preview && viewer.is_markdown();
    if preview {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down if key.modifiers.is_empty() => {
                scroll_preview(viewer, 1);
                return true;
            }
            KeyCode::Char('k') | KeyCode::Up if key.modifiers.is_empty() => {
                scroll_preview(viewer, -1);
                return true;
            }
            _ => {}
        }
    }

    if page_down {
        scroll_viewer_by_page(viewer, page_step(viewer, false), true, preview);
        return true;
    }
    if page_up {
        scroll_viewer_by_page(viewer, page_step(viewer, false), false, preview);
        return true;
    }
    if half_down {
        scroll_viewer_by_page(viewer, page_step(viewer, true), true, preview);
        return true;
    }
    if half_up {
        scroll_viewer_by_page(viewer, page_step(viewer, true), false, preview);
        return true;
    }

    false
}

fn scroll_viewer_by_page(
    viewer: &mut FileViewerState,
    amount: usize,
    forward: bool,
    preview: bool,
) {
    if preview {
        let delta = if forward {
            amount as isize
        } else {
            -(amount as isize)
        };
        scroll_preview(viewer, delta);
    } else {
        scroll_source(viewer, amount, forward);
    }
}

fn scroll_preview(viewer: &mut FileViewerState, delta: isize) {
    if delta >= 0 {
        viewer.viewport_top = viewer.viewport_top.saturating_add(delta as usize);
    } else {
        viewer.viewport_top = viewer.viewport_top.saturating_sub(delta.unsigned_abs());
    }
}

fn scroll_source(viewer: &mut FileViewerState, amount: usize, forward: bool) {
    let total = viewer.surface.textarea.lines().len();
    if total == 0 {
        viewer.viewport_top = 0;
        return;
    }

    let (row, col) = viewer.surface.textarea.cursor_pos();
    let target_row = if forward {
        row.saturating_add(amount).min(total.saturating_sub(1))
    } else {
        row.saturating_sub(amount)
    };
    vim_textarea::move_cursor_to(&mut viewer.surface.textarea, target_row, col);
    if !viewer.folds.folded_ranges.is_empty() {
        skip_folded_cursor(viewer, forward);
    }

    let next_top = if forward {
        viewer.viewport_top.saturating_add(amount)
    } else {
        viewer.viewport_top.saturating_sub(amount)
    };
    viewer.viewport_top = next_top;
}

/// Whether a terminal coordinate falls inside the most recently rendered file
/// viewer body. The title, border, and command/search prompt are deliberately
/// excluded so they keep their existing behavior.
pub fn mouse_targets_viewer(viewer: &FileViewerState, col: u16, row: u16) -> bool {
    viewer.mouse_layout.editor_area.is_some_and(|area| {
        col >= area.x
            && col < area.x.saturating_add(area.width)
            && row >= area.y
            && row < area.y.saturating_add(area.height)
    })
}

/// Set the source cursor from a click in the rendered file editor.
///
/// The renderer records every visible wrapped row, so clicks remain accurate
/// with line wrapping and collapsed folds. Clicking the gutter puts the cursor
/// at the start of that source row; clicking beyond the text clamps to EOL.
pub fn set_cursor_from_mouse(viewer: &mut FileViewerState, col: u16, row: u16) -> bool {
    if !mouse_targets_viewer(viewer, col, row) || (viewer.markdown_preview && viewer.is_markdown())
    {
        return false;
    }

    let Some(content_area) = viewer.mouse_layout.content_area else {
        return false;
    };
    let Some(screen_row) = row.checked_sub(content_area.y).map(usize::from) else {
        return false;
    };
    let Some(hit) = viewer.mouse_layout.rows.get(screen_row).copied() else {
        return true;
    };

    let source_len = viewer
        .surface
        .textarea
        .lines()
        .get(hit.line)
        .map(|line| line.chars().count())
        .unwrap_or(0);
    let clicked_offset = col.saturating_sub(content_area.x) as usize;
    let target_col = if col < content_area.x {
        0
    } else {
        hit.char_start
            .saturating_add(clicked_offset)
            .min(hit.char_end)
            .min(source_len)
    };
    vim_textarea::move_cursor_to(&mut viewer.surface.textarea, hit.line, target_col);
    // A mouse click establishes a new vertical-motion column.
    viewer.surface.vim_state.desired_col = None;
    true
}

/// Scroll the file viewer in response to a mouse wheel event.
pub fn scroll_from_mouse(viewer: &mut FileViewerState, amount: usize, forward: bool) {
    if viewer.markdown_preview && viewer.is_markdown() {
        let delta = if forward {
            amount as isize
        } else {
            -(amount as isize)
        };
        scroll_preview(viewer, delta);
    } else {
        let delta = if forward {
            amount as isize
        } else {
            -(amount as isize)
        };
        vim_textarea::move_vertical_with_curswant(
            &mut viewer.surface.textarea,
            &mut viewer.surface.vim_state,
            delta,
            Some(viewer.surface.wrap_width.get()),
            viewer.surface.mode == PopupMode::Insert,
        );
        if !viewer.folds.folded_ranges.is_empty() {
            skip_folded_cursor(viewer, forward);
        }
        ensure_cursor_visible(viewer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_viewer_does_not_write_a_file_in_the_old_harness() {
        let scratch = tempfile::tempdir().unwrap();
        let old = scratch.path().join("old");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(
            old.join(rsi_common::identity::old_harness::HOME_MARKERS[0]),
            "untouched",
        )
        .unwrap();
        let kept = old.join("kept.txt");
        std::fs::write(&kept, "kept").unwrap();

        let refused = write_viewer_file(&kept, "overwritten").unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(write_viewer_file(&old.join("new.txt"), "new").is_err());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
        assert!(!old.join("new.txt").exists());

        let ordinary = scratch.path().join("ordinary.txt");
        write_viewer_file(&ordinary, "saved").unwrap();
        assert_eq!(std::fs::read_to_string(&ordinary).unwrap(), "saved");
    }

    #[test]
    fn plain_enter_inserts_newline_in_file_editor_with_submit_setting() {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        app.settings.submit_on_enter = true;
        let session_id = app.filtered_session_order[0];
        let Some(state) = app.sessions.get_mut(&session_id) else {
            panic!("session")
        };
        let mut viewer =
            FileViewerState::new(PathBuf::from("/tmp/editor-enter.txt"), "first".into());
        viewer.surface.mode = PopupMode::Insert;
        viewer
            .surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::End);
        state.file_viewer = Some(viewer);

        assert!(handle_file_viewer_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        ));
        let Some(viewer) = app
            .sessions
            .get(&session_id)
            .and_then(|state| state.file_viewer.as_ref())
        else {
            panic!("file viewer")
        };
        assert_eq!(viewer.surface.content(), "first\n");
        assert!(viewer.dirty);
    }

    /// Type `keys` into the active viewer (`\n` is Enter).
    fn viewer_keys(app: &mut crate::app::App, keys: &str) {
        for ch in keys.chars() {
            let code = if ch == '\n' {
                KeyCode::Enter
            } else {
                KeyCode::Char(ch)
            };
            assert!(handle_file_viewer_key(
                app,
                KeyEvent::new(code, KeyModifiers::NONE)
            ));
        }
    }

    fn viewer_of(app: &crate::app::App, session_id: Uuid) -> &FileViewerState {
        app.sessions[&session_id]
            .file_viewer
            .as_ref()
            .expect("viewer")
    }

    /// The viewer searches with the vim engine, in character columns, so a
    /// match after multibyte text is reached and highlighted exactly (#6588).
    #[test]
    fn search_lands_on_character_columns_after_multibyte_text() {
        crate::vim_textarea::reset_search_state();
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        app.sessions.get_mut(&session_id).unwrap().file_viewer = Some(FileViewerState::new(
            PathBuf::from("/tmp/viewer-search.txt"),
            "héllo wörld foo\nfoo".into(),
        ));
        viewer_keys(&mut app, "/fo");
        let viewer = viewer_of(&app, session_id);
        assert!(viewer.search.input_active);
        assert_eq!(viewer.search.input_buffer, "fo");
        assert_eq!(viewer.surface.textarea.cursor_pos(), (0, 12));
        viewer_keys(&mut app, "o\n");
        let viewer = viewer_of(&app, session_id);
        assert!(!viewer.search.input_active);
        assert_eq!(viewer.search.matches, vec![(0, 12, 15), (1, 0, 3)]);
        assert_eq!(viewer.search.current_match, 0);
        viewer_keys(&mut app, "n");
        assert_eq!(
            viewer_of(&app, session_id).surface.textarea.cursor_pos(),
            (1, 0)
        );
        viewer_keys(&mut app, "#");
        assert_eq!(
            viewer_of(&app, session_id).surface.textarea.cursor_pos(),
            (0, 12)
        );
    }

    /// `:s` runs in the engine; `:w` comes back to the viewer.
    #[test]
    fn colon_line_substitutes_and_hands_write_to_the_viewer() {
        crate::vim_textarea::reset_search_state();
        let path = make_temp_file("a foo\nb foo");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        open_viewer(&mut app, session_id, path.clone());
        viewer_keys(&mut app, ":%s/foo/bar/");
        let viewer = viewer_of(&app, session_id);
        assert!(viewer.command.active);
        assert_eq!(viewer.command.buffer, "%s/foo/bar/");
        viewer_keys(&mut app, "\n");
        let viewer = viewer_of(&app, session_id);
        assert!(!viewer.command.active);
        assert_eq!(viewer.surface.content(), "a bar\nb bar");
        assert!(viewer.dirty);
        viewer_keys(&mut app, ":w\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a bar\nb bar");
        assert!(!viewer_of(&app, session_id).dirty);
        std::fs::remove_file(&path).ok();
    }

    /// #6585 S10: the key after CTRL-Q and Replace-mode typing skip the
    /// bracket auto-pair; CTRL-O runs one command through the viewer's own
    /// normal-mode path and insert mode resumes.
    #[test]
    fn literal_replace_and_ctrl_o_keys_in_the_viewer() {
        let path = make_temp_file("ab");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        open_viewer(&mut app, session_id, path.clone());
        if let Some(viewer) = app
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.file_viewer.as_mut())
        {
            viewer.auto_pair = true;
        }
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        viewer_keys(&mut app, "i");
        assert!(handle_file_viewer_key(&mut app, ctrl('q')));
        viewer_keys(&mut app, "(");
        assert!(handle_file_viewer_key(&mut app, esc));
        assert_eq!(viewer_of(&app, session_id).surface.content(), "(ab");
        viewer_keys(&mut app, "Rx(");
        assert!(handle_file_viewer_key(&mut app, esc));
        assert_eq!(viewer_of(&app, session_id).surface.content(), "x(b");
        viewer_keys(&mut app, "A");
        assert!(handle_file_viewer_key(&mut app, ctrl('o')));
        assert_eq!(viewer_of(&app, session_id).surface.mode, PopupMode::Normal);
        viewer_keys(&mut app, "0y");
        let viewer = viewer_of(&app, session_id);
        assert_eq!(viewer.surface.content(), "yx(b");
        assert_eq!(viewer.surface.mode, PopupMode::Insert);
        assert!(viewer.dirty);
        std::fs::remove_file(&path).ok();
    }

    /// #6585 S11: `@a` replays through the viewer's own handler (insert
    /// mode and the auto-pair included); a half-typed `f`, `r` or `m` takes
    /// `q` and `z` instead of closing the viewer or starting a fold command.
    #[test]
    fn macros_replay_through_the_viewer_and_pending_commands_keep_q_and_z() {
        crate::vim_textarea::clear_registers();
        let path = make_temp_file("jA(\nab\ncd");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        open_viewer(&mut app, session_id, path.clone());
        if let Some(viewer) = app
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.file_viewer.as_mut())
        {
            viewer.auto_pair = true;
        }
        // The yanked line `jA(` runs as keys: down, append, an auto-paired `(`.
        viewer_keys(&mut app, "\"ay$@a");
        let viewer = viewer_of(&app, session_id);
        assert_eq!(viewer.surface.content(), "jA(\nab()\ncd");
        assert_eq!(viewer.surface.mode, PopupMode::Insert);
        assert!(!viewer.surface.vim_state.macros.running());
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(handle_file_viewer_key(&mut app, esc));
        // `fq` (no match), `rz` and `mq` keep the viewer open.
        viewer_keys(&mut app, "fqj0rzmqgg'q");
        let viewer = viewer_of(&app, session_id);
        assert_eq!(viewer.surface.content(), "jA(\nab()\nzd");
        assert_eq!(viewer.surface.textarea.cursor_pos(), (2, 0));
        std::fs::remove_file(&path).ok();
    }

    /// Ctrl-Q starts a block in the viewer (it closes the viewer only with
    /// Standard editing); `I` puts the typed text in every line (#6585 S12).
    #[test]
    fn ctrl_q_selects_a_block_and_block_insert_reaches_every_line() {
        crate::vim_textarea::clear_registers();
        let path = make_temp_file("abcd\nefgh\nijkl");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        open_viewer(&mut app, session_id, path.clone());
        let ctrl_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let key = |app: &mut crate::app::App, c: char| {
            let handled =
                handle_file_viewer_key(app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            assert!(handled, "{c}");
        };
        key(&mut app, 'l');
        assert!(handle_file_viewer_key(&mut app, ctrl_q));
        for c in "jld".chars() {
            key(&mut app, c);
        }
        let viewer = viewer_of(&app, session_id);
        assert_eq!(viewer.surface.content(), "ad\neh\nijkl");
        assert_eq!(viewer.surface.textarea.cursor_pos(), (0, 1));
        assert!(handle_file_viewer_key(&mut app, ctrl_q));
        viewer_keys(&mut app, "jjIX");
        assert!(handle_file_viewer_key(&mut app, esc));
        let viewer = viewer_of(&app, session_id);
        assert_eq!(viewer.surface.content(), "aXd\neXh\niXjkl");
        assert_eq!(viewer.surface.mode, PopupMode::Normal);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn visual_colon_substitutes_over_the_selected_lines() {
        // `Vj:` opens the line on `'<,'>` (#6585 S9); the third line keeps
        // its match.
        crate::vim_textarea::reset_search_state();
        let path = make_temp_file("a foo\nb foo\nc foo");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        open_viewer(&mut app, session_id, path.clone());
        viewer_keys(&mut app, "Vj:");
        let viewer = viewer_of(&app, session_id);
        assert!(viewer.command.active);
        assert_eq!(viewer.command.buffer, "'<,'>");
        viewer_keys(&mut app, "s/foo/bar/\n");
        let viewer = viewer_of(&app, session_id);
        assert_eq!(viewer.surface.content(), "a bar\nb bar\nc foo");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn mouse_wheel_moves_through_wrapped_source_rows() {
        let mut viewer = FileViewerState::new(PathBuf::from("/tmp/wrapped.txt"), "x".repeat(80));
        viewer.surface.wrap_width.set(10);

        scroll_from_mouse(&mut viewer, 3, true);

        assert_eq!(viewer.surface.textarea.cursor_pos(), (0, 30));
    }

    #[test]
    fn test_fold_regions_rust_function() {
        let src = "fn foo() {\n    let x = 1;\n}\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter::Language::from(tree_sitter_rust::LANGUAGE))
            .unwrap();
        let tree = parser.parse(src, None).unwrap();

        let mut folds = FoldState::default();
        recompute_foldable_regions(&mut folds, &tree);

        assert!(
            folds
                .foldable_regions
                .iter()
                .any(|&(s, e)| s == 0 && e == 2),
            "expected block fold region (0, 2), got: {:?}",
            folds.foldable_regions
        );
    }

    #[test]
    fn test_cursor_skip_over_fold() {
        let mut folds = FoldState::default();
        folds.folded_ranges.insert((0, 3));

        let row: usize = 2;
        let fold = folds
            .folded_ranges
            .iter()
            .find(|&&(start, end)| row > start && row <= end)
            .copied();
        let (start, end) = fold.unwrap();
        let expected_target = end + 1;
        assert_eq!(expected_target, 4);
        assert_eq!(start, 0);
    }

    // --- auto-pair multibyte regression tests ---
    // Pre-fix, handle_auto_pair peeked next/prev chars via byte slices indexed
    // with the char-based cursor column, panicking mid-char on multibyte lines.

    fn viewer_with(content: &str) -> FileViewerState {
        FileViewerState::new(
            std::path::PathBuf::from("/nonexistent/rsi_test_auto_pair.txt"),
            content.to_string(),
        )
    }

    #[test]
    fn test_auto_pair_insert_after_multibyte() {
        let mut viewer = viewer_with("é");
        // Cursor after the multibyte char (char col 1; byte offset 2).
        viewer
            .surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::End);

        let key = KeyEvent::new(KeyCode::Char('('), KeyModifiers::NONE);
        let result = handle_auto_pair(&mut viewer, key);

        assert_eq!(result, Some(true));
        assert_eq!(viewer.surface.textarea.lines(), &["é()"]);
        // Cursor stepped back between the pair.
        assert_eq!(viewer.surface.textarea.cursor_pos(), (0, 2));
    }

    #[test]
    fn test_auto_pair_backspace_between_pair_after_multibyte() {
        let mut viewer = viewer_with("✨()");
        // Cursor between the brackets (char col 2; the emoji is 3 bytes, so
        // pre-fix both the next- and prev-char byte slices landed mid-char).
        viewer
            .surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 2));

        let key = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
        let result = handle_auto_pair(&mut viewer, key);

        assert_eq!(result, Some(true));
        assert_eq!(viewer.surface.textarea.lines(), &["✨"]);
    }

    #[test]
    fn test_auto_pair_close_skip_over_after_multibyte() {
        let mut viewer = viewer_with("é()");
        // Cursor between the brackets; typing `)` should skip over the
        // existing close instead of inserting a new one.
        viewer
            .surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 2));

        let key = KeyEvent::new(KeyCode::Char(')'), KeyModifiers::NONE);
        let result = handle_auto_pair(&mut viewer, key);

        assert_eq!(result, Some(false));
        assert_eq!(viewer.surface.textarea.lines(), &["é()"]);
        assert_eq!(viewer.surface.textarea.cursor_pos(), (0, 3));
    }

    /// `.` replays an insert whose brackets auto-pair put in and stepped
    /// over, not just the typed `x` (#6585 S5).
    #[test]
    fn test_auto_pair_edits_replay_with_dot() {
        let mut viewer = viewer_with("ab");
        viewer.surface.mode = PopupMode::Insert;
        viewer.surface.vim_state.begin_insert_as('i');
        let config = InputSurfaceConfig {
            pass_through_unhandled: false,
            available_commands: &[],
            working_dir: None,
            submit_on_enter: false,
            standard_editing: false,
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::FileViewer,
            ),
        };
        let ch = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        assert_eq!(handle_auto_pair(&mut viewer, ch('(')), Some(true));
        input_surface::handle_key(&mut viewer.surface, ch('x'), &config);
        assert_eq!(handle_auto_pair(&mut viewer, ch(')')), Some(false));
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        input_surface::handle_key(&mut viewer.surface, esc, &config);
        assert_eq!(viewer.surface.textarea.lines(), &["(x)ab"]);
        assert_eq!(viewer.surface.textarea.cursor_pos(), (0, 2));
        crate::vim_textarea::handle_vim_normal(
            &mut viewer.surface.textarea,
            &mut viewer.surface.vim_state,
            ch('.'),
            None,
        );
        assert_eq!(viewer.surface.textarea.lines(), &["(x(x))ab"]);
        assert_eq!(viewer.surface.textarea.cursor_pos(), (0, 4));
    }

    // --- External-edit detection tests (RSI #387) ---

    fn make_temp_file(content: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("rsi_test_{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&path, content).unwrap();
        path
    }

    fn open_viewer(app: &mut crate::app::App, session_id: Uuid, path: std::path::PathBuf) {
        open_path_in_session(app, session_id, path);
    }

    #[test]
    fn reopen_clean_cache_with_external_change_reloads_from_disk() {
        let path = make_temp_file("original content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open — creates viewer with disk_content = "original content"
        open_viewer(&mut app, session_id, path.clone());
        // Close viewer (caches it, clean state)
        close_viewer(&mut app, session_id);

        // External edit
        std::fs::write(&path, "externally modified content").unwrap();

        // Reopen — should reload from disk since cache is clean
        open_viewer(&mut app, session_id, path.clone());

        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        assert_eq!(viewer.surface.content(), "externally modified content");
        assert!(viewer.external_conflict.is_none());
        assert!(!viewer.dirty);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn reopen_dirty_cache_with_external_change_preserves_draft() {
        let path = make_temp_file("original content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open
        open_viewer(&mut app, session_id, path.clone());

        // Make the viewer dirty (simulate unsaved edits)
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
            viewer
                .surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::End);
            viewer.surface.textarea.insert_str(" [edited]");
        }

        // Close viewer (caches dirty state)
        close_viewer(&mut app, session_id);

        // External edit
        std::fs::write(&path, "externally modified content").unwrap();

        // Reopen — should preserve draft and set conflict
        open_viewer(&mut app, session_id, path.clone());

        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        // Draft is preserved
        assert_eq!(viewer.surface.content(), "original content [edited]");
        assert!(viewer.dirty);
        // Conflict is set with the external content
        assert_eq!(
            viewer.external_conflict,
            Some("externally modified content".to_string())
        );
        let Some(notice) = app.notifications.back() else {
            panic!("conflict notification expected");
        };
        assert_eq!(notice.kind, crate::types::NotificationKind::OperationFailed);
        assert!(notice.message.contains("External change detected"));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn external_edit_then_reopen_and_save_preserves_both_versions() {
        let path = make_temp_file("original");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        open_viewer(&mut app, session_id, path.clone());
        {
            let viewer = app
                .sessions
                .get_mut(&session_id)
                .unwrap()
                .file_viewer
                .as_mut()
                .unwrap();
            viewer
                .surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::End);
            viewer.surface.textarea.insert_str(" draft");
            viewer.dirty = true;
        }
        close_viewer(&mut app, session_id);
        std::fs::write(&path, "external").unwrap();
        open_viewer(&mut app, session_id, path.clone());

        assert!(!save_file(&mut app, session_id, false));
        let viewer = app
            .sessions
            .get(&session_id)
            .unwrap()
            .file_viewer
            .as_ref()
            .unwrap();
        assert_eq!(viewer.surface.content(), "original draft");
        assert_eq!(viewer.external_conflict.as_deref(), Some("external"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn reopen_no_external_change_reuses_cached_viewer() {
        let path = make_temp_file("unchanged content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open
        open_viewer(&mut app, session_id, path.clone());

        // Make dirty
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
            viewer
                .surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::End);
            viewer.surface.textarea.insert_str(" [edited]");
        }

        // Close viewer (caches dirty state)
        close_viewer(&mut app, session_id);

        // No external edit — reopen should reuse cached viewer
        open_viewer(&mut app, session_id, path.clone());

        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        assert_eq!(viewer.surface.content(), "unchanged content [edited]");
        assert!(viewer.dirty);
        assert!(viewer.external_conflict.is_none());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_with_no_external_change_succeeds_and_updates_snapshot() {
        let path = make_temp_file("original content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open
        open_viewer(&mut app, session_id, path.clone());

        // Edit
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
            viewer
                .surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::End);
            viewer.surface.textarea.insert_str(" [edited]");
        }

        // Save (no external change)
        save_file(&mut app, session_id, false);

        // Verify disk content
        let disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(disk, "original content [edited]");

        // Verify viewer state
        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        assert!(!viewer.dirty);
        assert!(viewer.external_conflict.is_none());
        assert_eq!(viewer.disk_content, "original content [edited]");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_with_external_change_refused_and_sets_conflict() {
        let path = make_temp_file("original content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open
        open_viewer(&mut app, session_id, path.clone());

        // Edit
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
            viewer
                .surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::End);
            viewer.surface.textarea.insert_str(" [edited]");
        }

        // External edit
        std::fs::write(&path, "externally modified").unwrap();

        // Save should be refused
        save_file(&mut app, session_id, false);

        // Verify disk content was NOT overwritten
        let disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(disk, "externally modified");

        // Verify viewer state: still dirty, conflict set
        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        assert!(viewer.dirty);
        assert_eq!(
            viewer.external_conflict,
            Some("externally modified".to_string())
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn force_save_with_external_change_overwrites_disk() {
        let path = make_temp_file("original content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open
        open_viewer(&mut app, session_id, path.clone());

        // Edit
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
            viewer
                .surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::End);
            viewer.surface.textarea.insert_str(" [edited]");
        }

        // External edit
        std::fs::write(&path, "externally modified").unwrap();

        // Force save should overwrite
        save_file(&mut app, session_id, true);

        // Verify disk content was overwritten
        let disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(disk, "original content [edited]");

        // Verify viewer state
        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        assert!(!viewer.dirty);
        assert!(viewer.external_conflict.is_none());
        assert_eq!(viewer.disk_content, "original content [edited]");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_buffer_matching_disk_is_noop_not_conflict() {
        let path = make_temp_file("original content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open — disk_content = "original content", buffer = "original content"
        open_viewer(&mut app, session_id, path.clone());

        // Mark dirty and edit the buffer to match the disk content exactly.
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
            *viewer.surface.textarea = ratatui_textarea::TextArea::from(["original content"]);
        }

        // Now change the disk content to something different — the external
        // change will be detected, but the buffer already matches the new
        // disk content, so the noop branch fires (no data loss, no conflict).
        std::fs::write(&path, "external change").unwrap();

        // Set buffer to match the NEW disk content to trigger the noop branch.
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            *viewer.surface.textarea = ratatui_textarea::TextArea::from(["external change"]);
        }

        save_file(&mut app, session_id, false);

        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        // The noop branch should have cleared dirty and set disk_content to
        // the new content without setting a conflict.
        assert!(!viewer.dirty);
        assert!(viewer.external_conflict.is_none());
        assert_eq!(viewer.disk_content, "external change");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_and_close_success_closes_viewer() {
        let path = make_temp_file("saved content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        open_viewer(&mut app, session_id, path.clone());
        // Make a real edit so dirty = true
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.surface.textarea.insert_str(" edited");
            viewer.dirty = true;
        }

        execute_file_command(&mut app, session_id, "wq");

        let state = app.sessions.get(&session_id).unwrap();
        assert!(
            state.file_viewer.is_none(),
            "viewer should be closed after successful :wq"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            " editedsaved content",
            "disk content should match edited buffer"
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_and_close_refused_keeps_viewer_open() {
        let path = make_temp_file("disk content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        open_viewer(&mut app, session_id, path.clone());
        // Simulate external change while viewer has dirty draft
        std::fs::write(&path, "externally changed").unwrap();
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
        }

        execute_file_command(&mut app, session_id, "wq");

        let state = app.sessions.get(&session_id).unwrap();
        assert!(
            state.file_viewer.is_some(),
            "viewer should remain open after refused :wq (conflict)"
        );
        let viewer = state.file_viewer.as_ref().unwrap();
        assert!(
            viewer.external_conflict.is_some(),
            "conflict should be set after refused :wq"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "externally changed",
            "disk content should be preserved on refusal"
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_and_close_with_unreadable_disk_keeps_clean_viewer_open() {
        let path = make_temp_file("original");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        open_viewer(&mut app, session_id, path.clone());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        execute_file_command(&mut app, session_id, "wq");

        let viewer = app
            .sessions
            .get(&session_id)
            .unwrap()
            .file_viewer
            .as_ref()
            .unwrap();
        assert_eq!(viewer.surface.content(), "original");
        assert!(viewer.external_conflict.is_some());
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
    }

    #[test]
    fn save_refused_unreadable_file_preserves_disk_content() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("rsi_test_unreadable_{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&path, [0xFF, 0xFE, 0x00, 0x01]).unwrap();

        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // Open the viewer with a placeholder (viewer can be open without
        // being able to read the raw bytes — e.g. restored from cache).
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let mut viewer =
                crate::types::FileViewerState::new(path.clone(), "my draft".to_string());
            viewer.disk_content = String::from("placeholder");
            viewer.dirty = true;
            state.file_viewer = Some(viewer);
        }

        // Attempt save — read_to_string fails (non-UTF-8), so the save must
        // be refused and the disk content preserved.
        save_file(&mut app, session_id, false);

        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        assert!(
            viewer.external_conflict.is_some(),
            "non-UTF-8 file should set external_conflict on save attempt"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            [0xFF, 0xFE, 0x00, 0x01],
            "non-UTF-8 disk content must be preserved when save is refused"
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn open_different_file_preserves_dirty_draft_in_cache() {
        let path_a = make_temp_file("file A content");
        let path_b = make_temp_file("file B content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // Open file A and make a dirty edit
        open_viewer(&mut app, session_id, path_a.clone());
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.surface.textarea.insert_str(" my draft edit");
            viewer.dirty = true;
        }

        // Open file B — the dirty draft for A must be cached, not discarded
        open_viewer(&mut app, session_id, path_b.clone());

        let state = app.sessions.get(&session_id).unwrap();
        assert!(
            state
                .file_viewer
                .as_ref()
                .map(|v| v.file_path == path_b)
                .unwrap_or(false),
            "viewer should now show file B"
        );

        // Switch back to file A — the dirty draft must be restored from cache
        let restored = {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let cached = state
                .file_viewer_cache
                .remove(&path_a)
                .expect("dirty draft for A must be preserved in cache");
            assert!(cached.dirty, "restored draft must remain dirty");
            assert!(
                cached
                    .surface
                    .textarea
                    .lines()
                    .iter()
                    .any(|l| l.contains("my draft edit")),
                "restored draft must contain the user's edit"
            );
            state.file_viewer = Some(cached);
            true
        };
        assert!(restored);

        std::fs::remove_file(&path_a).ok();
        std::fs::remove_file(&path_b).ok();
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn activate_cached_viewer_preserves_dirty_draft_and_disk_conflict() {
        let path = std::path::PathBuf::from("helper-test.rs");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];
        let state = app.sessions.get_mut(&session_id).unwrap();
        assert!(!activate_cached_viewer(
            state,
            path.clone(),
            "original".into()
        ));
        let viewer = state.file_viewer.as_mut().unwrap();
        viewer
            .surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::End);
        viewer.surface.textarea.insert_str(" draft");
        viewer.dirty = true;
        assert!(activate_cached_viewer(state, path, "external".into()));
        let viewer = state.file_viewer.as_ref().unwrap();
        assert_eq!(viewer.surface.content(), "original draft");
        assert_eq!(viewer.external_conflict.as_deref(), Some("external"));
    }

    #[test]
    fn revert_clears_conflict_and_reloads_from_disk() {
        let path = make_temp_file("original content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open
        open_viewer(&mut app, session_id, path.clone());

        // Make dirty
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
            viewer
                .surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::End);
            viewer.surface.textarea.insert_str(" [edited]");
        }

        // Close, external edit, reopen to create conflict
        close_viewer(&mut app, session_id);
        std::fs::write(&path, "externally modified").unwrap();
        open_viewer(&mut app, session_id, path.clone());

        // Verify conflict is set
        {
            let state = app.sessions.get(&session_id).unwrap();
            let viewer = state.file_viewer.as_ref().unwrap();
            assert!(viewer.external_conflict.is_some());
        }

        // Revert via command
        execute_file_command(&mut app, session_id, "e!");

        // Verify conflict cleared and content reloaded from disk
        let state = app.sessions.get(&session_id).unwrap();
        let viewer = state.file_viewer.as_ref().unwrap();
        assert_eq!(viewer.surface.content(), "externally modified");
        assert!(!viewer.dirty);
        assert!(viewer.external_conflict.is_none());
        assert_eq!(viewer.disk_content, "externally modified");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_refused_then_force_save_clears_conflict() {
        let path = make_temp_file("original content");
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        let session_id = app.filtered_session_order[0];

        // First open
        open_viewer(&mut app, session_id, path.clone());

        // Edit
        {
            let state = app.sessions.get_mut(&session_id).unwrap();
            let viewer = state.file_viewer.as_mut().unwrap();
            viewer.dirty = true;
            viewer
                .surface
                .textarea
                .move_data_cursor(ratatui_textarea::CursorMove::End);
            viewer.surface.textarea.insert_str(" [edited]");
        }

        // External edit
        std::fs::write(&path, "externally modified").unwrap();

        // First save attempt refused
        save_file(&mut app, session_id, false);
        {
            let state = app.sessions.get(&session_id).unwrap();
            let viewer = state.file_viewer.as_ref().unwrap();
            assert!(viewer.external_conflict.is_some());
        }

        // Force save clears conflict
        save_file(&mut app, session_id, true);
        {
            let state = app.sessions.get(&session_id).unwrap();
            let viewer = state.file_viewer.as_ref().unwrap();
            assert!(viewer.external_conflict.is_none());
            assert!(!viewer.dirty);
        }

        std::fs::remove_file(&path).ok();
    }
}
