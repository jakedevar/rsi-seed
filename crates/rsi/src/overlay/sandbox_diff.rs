//! The Sandbox Diff view: opening it, its keys and the result of its read.
//!
//! The view is read-only. The sandbox is read off this task
//! (`rsi_tui_base::sandbox_diff`), and the only thing a key can change
//! outside the view is the clipboard.

use crate::app::App;
use crate::types::OverlayState;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_tui_base::sandbox_diff::{
    BringBack, ReadLimits, SandboxDiffRequest, SandboxDiffView, SandboxReading, read_sandbox,
};
use uuid::Uuid;

/// What a read of a sandbox gave, and which opening asked for it.
pub struct SandboxDiffResult {
    pub opening: u64,
    pub session_id: Uuid,
    pub reading: SandboxReading,
}

/// The line of a view opened with no session selected.
pub const NO_SESSION_LINE: &str =
    "No session is selected. Select a session in the list, then open this view again.";

/// Rows a half-page key scrolls.
const HALF_PAGE: isize = 10;

/// Opens the view for the selected session and starts reading its sandbox.
pub fn open_sandbox_diff(app: &mut App) {
    let request = app
        .selected_session_id()
        .and_then(|id| app.sessions.get(&id))
        .map(|state| SandboxDiffRequest {
            session_id: state.session.id,
            sandbox_root: state.session.sandbox_root.clone(),
            working_dir: state.session.working_dir.clone(),
        });
    let Some(request) = request else {
        open_without_a_session(app);
        return;
    };
    start_read(app, request);
}

fn open_without_a_session(app: &mut App) {
    app.sandbox_diff_opening += 1;
    let mut view = SandboxDiffView::reading(
        SandboxDiffRequest {
            session_id: Uuid::nil(),
            sandbox_root: None,
            working_dir: std::path::PathBuf::new(),
        },
        app.sandbox_diff_opening,
    );
    view.reading = Some(SandboxReading {
        refusal: Some(NO_SESSION_LINE.to_string()),
        bring_back: BringBack {
            refusal: Some("No command is offered: no session is selected.".to_string()),
            ..BringBack::default()
        },
        ..SandboxReading::default()
    });
    app.overlay = OverlayState::SandboxDiff(Box::new(view));
    app.mark_dirty();
}

/// Shows a new view as reading and reads the sandbox for it.
fn start_read(app: &mut App, request: SandboxDiffRequest) {
    app.sandbox_diff_opening += 1;
    let opening = app.sandbox_diff_opening;
    app.overlay =
        OverlayState::SandboxDiff(Box::new(SandboxDiffView::reading(request.clone(), opening)));
    app.mark_dirty();
    spawn_read(app, request, opening);
}

/// Reads the sandbox on a blocking thread. The result comes back over
/// `App::sandbox_diff_rx` with the number of the opening that asked for it.
fn spawn_read(app: &App, request: SandboxDiffRequest, opening: u64) {
    let results = app.sandbox_diff_tx.clone();
    tokio::task::spawn_blocking(move || {
        let reading = read_sandbox(&request, &ReadLimits::default());
        let _ = results.send(SandboxDiffResult {
            opening,
            session_id: request.session_id,
            reading,
        });
    });
}

/// Puts a result into the view that asked for it. A result for a view that
/// was closed, or opened again since, is dropped. `true` when the view changed.
pub fn apply_sandbox_diff_result(app: &mut App, result: SandboxDiffResult) -> bool {
    let OverlayState::SandboxDiff(view) = &mut app.overlay else {
        return false;
    };
    if view.opening != result.opening || view.request.session_id != result.session_id {
        return false;
    }
    view.take(result.reading);
    true
}

pub(super) fn handle_sandbox_diff_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            app.overlay = OverlayState::None;
            app.mark_dirty();
            return;
        }
        KeyCode::Char('y') => {
            copy_selected_command(app);
            return;
        }
        KeyCode::Char('r') => {
            read_again(app);
            return;
        }
        _ => {}
    }
    let OverlayState::SandboxDiff(view) = &mut app.overlay else {
        return;
    };
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('d') if control => view.scroll_by(HALF_PAGE),
        KeyCode::Char('u') if control => view.scroll_by(-HALF_PAGE),
        KeyCode::Char('j') | KeyCode::Down => view.scroll_by(1),
        KeyCode::Char('k') | KeyCode::Up => view.scroll_by(-1),
        KeyCode::PageDown => view.scroll_by(HALF_PAGE),
        KeyCode::PageUp => view.scroll_by(-HALF_PAGE),
        KeyCode::Char('g') | KeyCode::Home => view.scroll_to_top(),
        KeyCode::Char('G') | KeyCode::End => view.scroll_by(isize::MAX),
        KeyCode::Tab => view.select_next(),
        KeyCode::BackTab => view.select_previous(),
        _ => return,
    }
    app.mark_dirty();
}

fn copy_selected_command(app: &mut App) {
    let OverlayState::SandboxDiff(view) = &app.overlay else {
        return;
    };
    let picked = view
        .selected_command()
        .map(|(name, command)| (name, command.to_string()));
    let Some((name, command)) = picked else {
        app.notify("No command to copy: this view offers none for this session");
        return;
    };
    rsi_tui_base::vim_textarea::write_clipboard(&command);
    app.notify(format!("Copied the {name} command"));
}

/// Reads the sandbox again. While a read is in flight the key does nothing:
/// the view keeps saying that it is reading, and no second read starts. The
/// view stays the same view, so the result is drawn with the command that was
/// selected and at the row the view stood at.
fn read_again(app: &mut App) {
    let OverlayState::SandboxDiff(view) = &mut app.overlay else {
        return;
    };
    if view.request.session_id.is_nil() || view.reading.is_none() {
        return;
    }
    app.sandbox_diff_opening += 1;
    let opening = app.sandbox_diff_opening;
    view.read_again(opening);
    let request = view.request.clone();
    app.mark_dirty();
    spawn_read(app, request, opening);
}

#[cfg(test)]
#[path = "sandbox_diff_tests.rs"]
mod tests;
