//! Reusable vim-modal text editing surface.
//!
//! Shared between input bar, prompt overlay, and input modal.
//! Provides the struct, key handler, and suggestion management.
//! Callers provide chrome (borders, mode pill, CWD line, hint bar)
//! and handle caller-specific concerns (grammar correction triggering,
//! clipboard paste, submit routing, draft persistence).

use crate::suggestions::{self, CommandSuggestion, SuggestionMode};
use crate::textarea_cursor::CursorPos;
use crate::types::PopupMode;
use crate::vim_textarea::{self, VimState};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::CursorMove;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

mod standard;

pub use standard::selected_text;
pub use standard::{enter_standard, has_selection};

/// Vim insert-mode entry style, mirroring standard vim semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InsertStyle {
    /// `i` — insert before cursor.
    Insert,
    /// `a` — append after cursor.
    Append,
    /// `o` — open line below and enter insert mode.
    OpenBelow,
    /// `O` — open line above and enter insert mode.
    OpenAbove,
}

/// Full context from a prompt compilation, preserved for persistence.
#[derive(Debug, Clone)]
pub struct CompileContext {
    pub original_input: String,
    pub contract_status: String,
    pub layer_semantic: bool,
    pub layer_syntactic: bool,
    pub layer_deictic: bool,
    pub layer_discourse: bool,
    pub layer_pragmatic: bool,
}

/// Reusable vim-modal text editing surface.
/// Shared between input bar, prompt overlay, and new input modal.
#[derive(Debug, Clone)]
pub struct InputSurface {
    /// The textarea widget holding draft text.
    pub textarea: Box<ratatui_textarea::TextArea<'static>>,
    /// Current vim mode (Insert or Normal).
    pub mode: PopupMode,
    /// Vim editing state (operator-pending, visual mode, char search, etc.).
    pub vim_state: VimState,
    /// Indices into available commands matching current filter.
    pub filtered_indices: Vec<usize>,
    /// Currently highlighted suggestion index.
    pub selected_suggestion: usize,
    /// Whether suggestion dropdown is visible.
    pub suggestions_visible: bool,
    /// Which kind of suggestion dropdown is active (Command, File, or None).
    pub suggestion_mode: SuggestionMode,
    /// Cached file paths for `@` file suggestions (populated on-demand).
    pub file_paths: Vec<String>,
    /// True while a prompt correction request is in-flight.
    pub correction_in_flight: bool,
    /// Corrected text awaiting user acceptance.
    pub corrected_preview: Option<String>,
    /// Full compile context preserved alongside corrected_preview for persistence.
    pub corrected_compile_context: Option<CompileContext>,
    /// Render width of the textarea area, set each frame by the render function.
    /// Used by insert-mode auto-wrap to break long lines into real buffer lines.
    pub wrap_width: Cell<usize>,
    /// Standard (non-modal) editing is active for this surface (#1628). The
    /// owner sets it before each key from the operator's `editing_mode`; it
    /// is `false` for every Vim surface, so Vim behaviour is untouched.
    pub standard_editing: bool,
    /// Where the composer text was last drawn: the text area and the scroll
    /// offset in wrapped rows. Set by the renderer so a mouse click can be
    /// mapped back to a buffer position.
    pub text_geometry: Cell<Option<(ratatui::layout::Rect, u16)>>,
    /// Images pasted into this composer, in paste order. They show as chips
    /// beside the input, never as text in the draft; submit appends their
    /// `@path` references so delivery and paste retention are unchanged.
    pub attachments: Vec<PendingImage>,
    /// Where each attachment chip was last drawn (set by the renderer) so a
    /// mouse click maps back to an attachment index.
    pub attachment_hits: RefCell<Vec<(ratatui::layout::Rect, usize)>>,
}

/// An image waiting in the composer, already saved to the paste directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingImage {
    /// Saved file the `@path` reference points at.
    pub path: PathBuf,
    /// Short description for the chip, e.g. `1280x720 png`.
    pub detail: String,
}

impl PendingImage {
    /// Describe a saved image from its file header (`WxH ext`).
    pub fn from_path(path: PathBuf) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("img")
            .to_string();
        let detail = match image::image_dimensions(&path) {
            Ok((w, h)) => format!("{w}x{h} {ext}"),
            Err(_) => ext,
        };
        Self { path, detail }
    }

    /// The `@path ` token delivered to the daemon exactly as a pasted
    /// reference was before attachments existed.
    pub fn reference(&self) -> String {
        format!("@{} ", self.path.display())
    }
}

impl Default for InputSurface {
    fn default() -> Self {
        let mut textarea = ratatui_textarea::TextArea::default();
        textarea.set_cursor_line_style(ratatui::style::Style::default());
        textarea.set_block(ratatui::widgets::Block::default());
        Self {
            textarea: Box::new(textarea),
            mode: PopupMode::Normal,
            vim_state: VimState::default(),
            filtered_indices: Vec::new(),
            selected_suggestion: 0,
            suggestions_visible: false,
            suggestion_mode: SuggestionMode::None,
            file_paths: Vec::new(),
            correction_in_flight: false,
            corrected_preview: None,
            corrected_compile_context: None,
            wrap_width: Cell::new(0),
            standard_editing: false,
            text_geometry: Cell::new(None),
            attachments: Vec::new(),
            attachment_hits: RefCell::new(Vec::new()),
        }
    }
}

impl InputSurface {
    /// Create a surface that starts in insert mode (for overlays).
    pub fn new_insert() -> Self {
        let mut surface = Self {
            mode: PopupMode::Insert,
            ..Self::default()
        };
        // What is typed before the first Esc is an `i` change for `.`.
        surface.vim_state.begin_insert();
        surface
    }

    /// Create a surface starting in insert mode with pre-filled content.
    pub fn new_insert_with_content(lines: Vec<String>) -> Self {
        let mut textarea = ratatui_textarea::TextArea::new(lines);
        textarea.set_cursor_line_style(ratatui::style::Style::default());
        textarea.set_block(ratatui::widgets::Block::default());
        let mut surface = Self {
            textarea: Box::new(textarea),
            mode: PopupMode::Insert,
            ..Self::default()
        };
        surface.vim_state.begin_insert();
        surface
    }

    /// Get the text content as a single string.
    pub fn content(&self) -> String {
        self.textarea.lines().join("\n")
    }

    /// Get the trimmed text content.
    pub fn content_trimmed(&self) -> String {
        self.content().trim().to_string()
    }

    /// Get text content for sending: exactly what was typed, minus trailing
    /// whitespace at the very end of the message (#6582).
    ///
    /// Display wrapping is visual only (`compute_visual_lines`); the buffer
    /// never holds wrap-inserted newlines, so every newline, blank line and
    /// inner space is the operator's own and is delivered byte-identical.
    pub fn content_for_send(&self) -> String {
        self.content().trim_end().to_string()
    }

    /// Whether the textarea has any non-empty content.
    pub fn has_content(&self) -> bool {
        self.textarea.lines().iter().any(|l| !l.is_empty())
    }

    /// Reset the textarea to empty and return to normal mode.
    pub fn clear(&mut self) {
        let mut textarea = ratatui_textarea::TextArea::default();
        textarea.set_cursor_line_style(ratatui::style::Style::default());
        textarea.set_block(ratatui::widgets::Block::default());
        *self.textarea = textarea;
        self.mode = if self.standard_editing {
            PopupMode::Insert
        } else {
            PopupMode::Normal
        };
        self.vim_state.reset_transient();
        // A new buffer starts a new undo history and new marks.
        self.vim_state.undo.reset();
        self.vim_state.reset_marks();
        self.suggestions_visible = false;
        self.filtered_indices.clear();
        self.suggestion_mode = SuggestionMode::None;
        self.file_paths.clear();
        self.attachments.clear();
        self.attachment_hits.borrow_mut().clear();
    }

    /// Add a pasted image as a chip, leaving the draft text untouched.
    pub fn add_attachment(&mut self, path: PathBuf) {
        self.attachments.push(PendingImage::from_path(path));
    }

    /// Remove the attachment at `index`; the rest keep their order. The
    /// image file was written by this paste, so it is deleted too.
    pub fn remove_attachment(&mut self, index: usize) -> bool {
        if index >= self.attachments.len() {
            return false;
        }
        let removed = self.attachments.remove(index);
        let _ = std::fs::remove_file(&removed.path);
        self.attachment_hits.borrow_mut().clear();
        true
    }

    /// The attachment whose chip covers a screen cell, if any.
    pub fn attachment_at(&self, col: u16, row: u16) -> Option<usize> {
        self.attachment_hits
            .borrow()
            .iter()
            .find(|(rect, _)| {
                col >= rect.x
                    && col < rect.x + rect.width
                    && row >= rect.y
                    && row < rect.y + rect.height
            })
            .map(|(_, index)| *index)
    }

    /// The text to send for `text` plus the remaining attachments, in order.
    /// Text-only messages are returned unchanged.
    pub fn compose_with_attachments(&self, text: &str) -> String {
        if self.attachments.is_empty() {
            return text.to_string();
        }
        let refs: String = self
            .attachments
            .iter()
            .map(PendingImage::reference)
            .collect();
        if text.is_empty() {
            return refs.trim_end().to_string();
        }
        format!("{text} {}", refs.trim_end())
    }

    /// Enter insert mode with vim-style cursor positioning.
    pub fn enter_insert(&mut self, style: InsertStyle) {
        let command = match style {
            InsertStyle::Insert => 'i',
            InsertStyle::Append => {
                self.textarea.move_data_cursor(CursorMove::Forward);
                'a'
            }
            InsertStyle::OpenBelow => {
                self.textarea.move_data_cursor(CursorMove::End);
                self.textarea.insert_newline();
                'o'
            }
            InsertStyle::OpenAbove => {
                self.textarea.move_data_cursor(CursorMove::Head);
                self.textarea.insert_newline();
                self.textarea.move_data_cursor(CursorMove::Up);
                'O'
            }
        };
        self.mode = PopupMode::Insert;
        self.vim_state.reset_transient();
        // The insert is a change `.` repeats (#6585 S5).
        self.vim_state.begin_insert_as(command);
    }

    /// Insert clipboard text as data, without routing its characters through
    /// vim or textarea key bindings.
    pub fn insert_pasted_text(&mut self, text: &str) {
        // An open `/` `?` `:` line takes the paste, as neovim's does (#6673).
        if !self.standard_editing
            && vim_textarea::paste_into_cmdline(&mut self.textarea, &mut self.vim_state, text)
        {
            return;
        }
        if self.mode != PopupMode::Insert {
            self.enter_insert(InsertStyle::Insert);
        }
        let inserting = self
            .vim_state
            .recording_change
            .as_ref()
            .is_some_and(|rec| rec.inserting);
        if !inserting {
            self.vim_state.begin_insert();
        }
        self.vim_state.record_insert_replace(0, text);
        let cursor = self.textarea.cursor_pos();
        self.vim_state.undo.before_insert_key(&self.textarea);
        self.textarea.insert_str(text);
        self.vim_state.undo.after_insert_key(&self.textarea, cursor);
    }

    /// The vim engine's `/`, `?` or `:` line is open: it takes every key
    /// until Enter or Esc, before the owner's own bindings (#6673).
    #[must_use]
    pub fn cmdline_open(&self) -> bool {
        !self.standard_editing && self.vim_state.cmdline.is_some()
    }

    /// Take the message the engine's last command left for the operator
    /// (`E486: Pattern not found: x`, `search hit BOTTOM, continuing at TOP`,
    /// a substitute count). A surface with no `:` commands of its own reports
    /// a `:` command the engine does not run as neovim does:
    /// `E492: Not an editor command: w` (#6673).
    pub fn take_engine_message(&mut self) -> Option<String> {
        let message = self.vim_state.take_message();
        match self.vim_state.take_pending_ex() {
            Some(cmd) => Some(format!("E492: Not an editor command: {cmd}")),
            None => message,
        }
    }
}

/// Whether an engine message is an error (`E486: ...`), which a surface shows
/// as one, rather than information.
#[must_use]
pub fn is_engine_error(message: &str) -> bool {
    let mut chars = message.chars();
    chars.next() == Some('E') && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// Result of processing a key through an InputSurface.
#[derive(Debug)]
pub enum InputAction {
    /// Key was consumed by the surface (mode change, text edit, suggestion nav, etc.).
    Consumed,
    /// User submitted the content (Ctrl+Enter from any mode).
    Submit(String),
    /// User requested to close without submitting (q in normal mode for overlays).
    Close,
    /// Key was not handled — caller should process it (only returned in pass-through mode).
    Passthrough(KeyEvent),
    /// User accepted or denied a compiled prompt. Carries persistence data.
    CompileDecision {
        accepted: bool,
        context: CompileContext,
        compiled_output: String,
    },
}

/// Configuration for how an InputSurface behaves in a specific context.
pub struct InputSurfaceConfig<'a> {
    /// If true, unhandled normal-mode keys return Passthrough instead of Consumed.
    /// Used by the input bar to let keys fall through to session detail.
    pub pass_through_unhandled: bool,
    /// Available commands for suggestion autocomplete.
    pub available_commands: &'a [CommandSuggestion],
    /// Working directory for `@` file suggestions. `None` disables file completion.
    pub working_dir: Option<&'a Path>,
    /// When true, plain Enter in insert mode submits; Shift+Enter inserts a newline.
    /// When false, only Ctrl+Enter submits and plain Enter inserts a newline (legacy).
    /// Ctrl+Enter from any mode always submits regardless of this flag.
    pub submit_on_enter: bool,
    /// Standard (non-modal) editing instead of the vim modes (#1628). Owners
    /// pass the operator's live `editing_mode` on every key, so a settings
    /// change applies on the next key.
    pub standard_editing: bool,
    /// Vim engine features this surface allows (#6585). Owners pass
    /// `VimCaps::for_surface(..)`, which leaves off each key an RSI binding
    /// on that surface pre-empts.
    pub vim_caps: crate::vim_textarea::VimCaps,
}

/// Process a key event through the InputSurface.
///
/// Handles: Ctrl+Enter (submit), correction preview accept/discard,
/// insert mode editing + suggestions (including textarea Ctrl bindings),
/// normal mode vim commands.
///
/// Does NOT handle: grammar correction triggering (caller-specific),
/// clipboard paste (needs app context), Ctrl+T/Ctrl+S overlay-specific submits,
/// Ctrl+M model selector (overlay-specific).
pub fn handle_key(
    surface: &mut InputSurface,
    key: KeyEvent,
    config: &InputSurfaceConfig<'_>,
) -> InputAction {
    // A macro being recorded keeps every key typed here (#6585 S11); a key
    // the surface hands back to its owner is not an editing key.
    let vim = !config.standard_editing;
    if vim {
        surface.vim_state.macros.typed(key);
    }
    let action = handle_key_once(surface, key, config);
    if vim && matches!(action, InputAction::Passthrough(_)) {
        surface.vim_state.macros.untype();
    }
    replay_macro(surface, config);
    action
}

/// Feed the keys of a macro the last key started (`@a`) back through the
/// surface, as if typed. A key the surface would hand to its owner (an empty
/// input bar's session keys) is dropped. Nested calls (a surface handler
/// that itself calls [`handle_key_once`]) leave the replay to the outer one.
pub fn replay_macro(surface: &mut InputSurface, config: &InputSurfaceConfig<'_>) {
    if surface.vim_state.macros.running() || !surface.vim_state.macros.has_queued() {
        return;
    }
    while let Some(key) = surface.vim_state.macros.next_key() {
        handle_key_once(surface, key, config);
    }
    if let Some(message) = surface.vim_state.macros.end_run() {
        surface.vim_state.message = Some(message);
    }
}

/// [`handle_key`] for one key, without recording it into a macro or
/// replaying one (the file viewer replays through its own key handler).
pub fn handle_key_once(
    surface: &mut InputSurface,
    key: KeyEvent,
    config: &InputSurfaceConfig<'_>,
) -> InputAction {
    surface.standard_editing = config.standard_editing;

    // 0. The engine's open `/` `?` `:` line takes every key, Ctrl+Enter, Esc
    //    and Ctrl-Q included (#6673): Enter runs it, Esc or CTRL-C cancels it.
    //    A line insert-mode CTRL-O opened returns to insert mode once it
    //    closes, as any CTRL-O command does.
    if surface.cmdline_open() {
        let action = vim_textarea::handle_vim_normal(
            &mut surface.textarea,
            &mut surface.vim_state,
            key,
            None,
        );
        after_ctrl_o_command(surface, action);
        return InputAction::Consumed;
    }

    // 1. Ctrl+Enter submits from any mode (even if empty — caller decides behavior)
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Enter {
        let content = surface.content_for_send();
        return InputAction::Submit(content);
    }

    // 2. Correction preview intercept (before mode-specific handling)
    if let Some(ref preview) = surface.corrected_preview {
        let is_clarify = preview.starts_with("CLARIFY:");
        match key.code {
            KeyCode::Char('a') if !is_clarify => {
                let preview = surface.corrected_preview.take().unwrap();
                let context = surface.corrected_compile_context.take();
                let lines: Vec<String> = preview.lines().map(str::to_string).collect();
                let mut new_ta = ratatui_textarea::TextArea::new(lines.clone());
                new_ta.set_cursor_line_style(ratatui::style::Style::default());
                new_ta.set_block(ratatui::widgets::Block::default());
                let compiled_output = lines.join("\n");
                *surface.textarea = new_ta;
                surface.mode = PopupMode::Insert;
                return match context {
                    Some(ctx) => InputAction::CompileDecision {
                        accepted: true,
                        context: ctx,
                        compiled_output,
                    },
                    None => InputAction::Consumed,
                };
            }
            KeyCode::Char('d') | KeyCode::Esc => {
                let compiled_output = surface.corrected_preview.take().unwrap_or_default();
                let context = surface.corrected_compile_context.take();
                return match context {
                    Some(ctx) => InputAction::CompileDecision {
                        accepted: false,
                        context: ctx,
                        compiled_output,
                    },
                    None => InputAction::Consumed,
                };
            }
            _ => {}
        }
    }

    // 3. Standard (non-modal) editing replaces both vim modes (#1628).
    if surface.standard_editing {
        return standard::handle_standard_key(surface, key, config);
    }

    // 4. Mode-specific handling
    match surface.mode {
        PopupMode::Insert => handle_insert_mode(surface, key, config),
        PopupMode::Normal => handle_normal_mode(surface, key, config),
    }
}

/// Handle keys in insert mode. The undo history learns where the session's
/// first edit happened (#6585 S7).
fn handle_insert_mode(
    surface: &mut InputSurface,
    key: KeyEvent,
    config: &InputSurfaceConfig<'_>,
) -> InputAction {
    let cursor = surface.textarea.cursor_pos();
    surface.vim_state.undo.before_insert_key(&surface.textarea);
    let action = insert_mode_key(surface, key, config);
    surface
        .vim_state
        .undo
        .after_insert_key(&surface.textarea, cursor);
    action
}

fn insert_mode_key(
    surface: &mut InputSurface,
    key: KeyEvent,
    config: &InputSurfaceConfig<'_>,
) -> InputAction {
    // A half-typed `CTRL-R {reg}` or `CTRL-Q {char}` takes the next key,
    // Esc included (#6585 S10).
    if vim_textarea::insert_pending(&surface.vim_state) {
        return engine_insert_key(surface, key, config);
    }

    // Non-pass-through: Ctrl+Q closes even while inserting (the new-session
    // modal must be quittable from insert mode). Pass-through surfaces (the
    // session input bar) keep feeding unhandled chords to their caller, and
    // a surface with the literal-insert cap (the file viewer) gives it to
    // the engine as `CTRL-Q`.
    if !config.pass_through_unhandled
        && key.code == KeyCode::Char('q')
        && key.modifiers == KeyModifiers::CONTROL
        && !config.vim_caps.has(vim_textarea::VimCap::InsertLiteral)
    {
        return InputAction::Close;
    }

    if let Some(action) = handle_suggestion_keys(surface, key, config) {
        return action;
    }

    // Plain Enter submits when submit_on_enter is true (and suggestion popup is
    // not handling it — that branch returns above). Explicit modifier equality
    // ensures Shift+Enter and Alt+Enter still fall through to native textarea
    // input (Shift+Enter → newline; Alt+Enter → ignored).
    if config.submit_on_enter && key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE {
        let content = surface.content_for_send();
        return InputAction::Submit(content);
    }

    // Esc → normal mode
    if key.code == KeyCode::Esc {
        surface.mode = PopupMode::Normal;
        surface.suggestions_visible = false;
        // Repeats a counted insert, keeps the change for `.` and steps the
        // cursor back, as neovim's Esc does (#6585 S5).
        vim_textarea::finish_insert(&mut surface.textarea, &mut surface.vim_state);
        return InputAction::Consumed;
    }

    // Pass-through mode: Up/Down pass through for session detail scroll
    if config.pass_through_unhandled
        && key.modifiers.is_empty()
        && matches!(key.code, KeyCode::Up | KeyCode::Down)
    {
        return InputAction::Passthrough(key);
    }

    // A cursor key ends the dot-repeat change (neovim's `start_arrow`) and
    // splits the undo step; every other key goes to the engine's insert
    // keys, which record what `.` replays.
    if !matches!(
        key.code,
        KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
    ) {
        return engine_insert_key(surface, key, config);
    }
    surface.vim_state.insert_cursor_moved();
    surface.vim_state.undo.split_session(&surface.textarea);

    // Plain arrow keys for cursor movement. Modified arrows use the textarea's
    // built-in bindings below (for example, Ctrl+Left/Right moves by word).
    match key.code {
        KeyCode::Left
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            surface.textarea.move_data_cursor(CursorMove::Back);
        }
        KeyCode::Right
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            surface.textarea.move_data_cursor(CursorMove::Forward);
        }
        KeyCode::Up
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            let wrap_width = surface.wrap_width.get();
            crate::vim_textarea::move_vertical_with_curswant(
                &mut surface.textarea,
                &mut surface.vim_state,
                -1,
                Some(wrap_width),
                true,
            );
        }
        KeyCode::Down
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            let wrap_width = surface.wrap_width.get();
            crate::vim_textarea::move_vertical_with_curswant(
                &mut surface.textarea,
                &mut surface.vim_state,
                1,
                Some(wrap_width),
                true,
            );
        }
        _ => {
            surface.textarea.input(key);
        }
    }

    // Update suggestions after input
    update_suggestions(surface, config.available_commands, config.working_dir);

    InputAction::Consumed
}

/// An insert-mode key for the engine's Insert / Replace keys (#6585 S10).
fn engine_insert_key(
    surface: &mut InputSurface,
    key: KeyEvent,
    config: &InputSurfaceConfig<'_>,
) -> InputAction {
    let outcome = vim_textarea::insert_key(
        &mut surface.textarea,
        &mut surface.vim_state,
        key,
        config.vim_caps,
    );
    match outcome {
        vim_textarea::InsertOutcome::Handled => {
            update_suggestions(surface, config.available_commands, config.working_dir);
        }
        // `CTRL-@` (and Esc ending a literal number) leave insert mode.
        vim_textarea::InsertOutcome::Stop => {
            surface.mode = PopupMode::Normal;
            surface.suggestions_visible = false;
            vim_textarea::finish_insert(&mut surface.textarea, &mut surface.vim_state);
        }
        // `CTRL-O`: one normal-mode command, then insert mode again.
        vim_textarea::InsertOutcome::CtrlO => {
            surface.mode = PopupMode::Normal;
            surface.suggestions_visible = false;
        }
    }
    InputAction::Consumed
}

/// After a normal-mode key on a surface whose insert-mode `CTRL-O` is
/// waiting for its command (#6585 S10): a command that entered insert mode
/// ends the wait; once the command is done, insert mode resumes. Returns
/// true when the surface is back in insert mode. Surfaces that run the
/// normal-mode engine themselves (the file viewer) call this too.
pub fn after_ctrl_o_command(surface: &mut InputSurface, action: vim_textarea::VimAction) -> bool {
    if surface.vim_state.ctrl_o.is_none() {
        return false;
    }
    if action == vim_textarea::VimAction::EnteredInsert {
        surface.vim_state.ctrl_o = None;
        return false;
    }
    if vim_textarea::resume_after_ctrl_o(&mut surface.textarea, &mut surface.vim_state) {
        surface.mode = PopupMode::Insert;
        return true;
    }
    false
}

/// Suggestion-popup keys shared by the vim insert handler and the standard
/// handler. Plain Enter follows the surface's primary action (submit/newline);
/// Tab is the explicit accept chord. `None` means the key is not a popup key.
fn handle_suggestion_keys(
    surface: &mut InputSurface,
    key: KeyEvent,
    config: &InputSurfaceConfig<'_>,
) -> Option<InputAction> {
    if !surface.suggestions_visible {
        return None;
    }
    match key.code {
        KeyCode::Esc => {
            surface.suggestions_visible = false;
            Some(InputAction::Consumed)
        }
        KeyCode::Tab => {
            let (row, col) = surface.textarea.cursor_pos();
            let before: String = surface.textarea.lines()[row].chars().take(col).collect();
            accept_suggestion(surface, config.available_commands, config.working_dir);
            record_completion(surface, row, &before);
            Some(InputAction::Consumed)
        }
        KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            move_suggestion_selection(surface, 1);
            Some(InputAction::Consumed)
        }
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            move_suggestion_selection(surface, -1);
            Some(InputAction::Consumed)
        }
        KeyCode::Down => {
            move_suggestion_selection(surface, 1);
            Some(InputAction::Consumed)
        }
        KeyCode::Up => {
            move_suggestion_selection(surface, -1);
            Some(InputAction::Consumed)
        }
        _ => None, // Fall through to normal input
    }
}

/// Record an accepted completion for dot repeat: the text before the cursor
/// on `row` was `before`; the completion replaced its tail.
fn record_completion(surface: &mut InputSurface, row: usize, before: &str) {
    let (now_row, col) = surface.textarea.cursor_pos();
    if now_row != row {
        return;
    }
    let after: String = surface.textarea.lines()[row].chars().take(col).collect();
    let common = before
        .chars()
        .zip(after.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let back = before.chars().count() - common;
    let text: String = after.chars().skip(common).collect();
    surface.vim_state.record_insert_replace(back, &text);
}

/// `u` with a step to undo or `CTRL-R` with one to redo, typed with no
/// command pending. An empty draft keeps these for the engine; neither key
/// has an RSI binding in the session view.
fn undo_key(surface: &InputSurface, key: KeyEvent) -> bool {
    if !surface.vim_state.is_idle() {
        return false;
    }
    let undo = &surface.vim_state.undo;
    match (key.code, key.modifiers) {
        (KeyCode::Char('u'), KeyModifiers::NONE) => undo.undo_depth() > 0,
        (KeyCode::Char('r'), KeyModifiers::CONTROL) => undo.redo_depth() > 0,
        _ => false,
    }
}

/// A plain `q` typed with no command pending while a macro is recording: it
/// ends the recording even on an empty draft.
fn ends_recording(surface: &InputSurface, key: KeyEvent) -> bool {
    surface.vim_state.macros.recording().is_some()
        && surface.vim_state.is_idle()
        && key.code == KeyCode::Char('q')
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Handle keys in normal mode.
fn handle_normal_mode(
    surface: &mut InputSurface,
    key: KeyEvent,
    config: &InputSurfaceConfig<'_>,
) -> InputAction {
    // Insert-mode `CTRL-O`: this key is (part of) its one command; it never
    // passes through or closes the surface (#6585 S10).
    let ctrl_o = surface.vim_state.ctrl_o.is_some();

    // Pass-through mode with empty content: all keys pass through, except
    // u / CTRL-R while the history can take the draft back (`dd` then `u`),
    // and the `q` that ends a macro recording (#6585 S11).
    if !ctrl_o
        && config.pass_through_unhandled
        && !surface.has_content()
        && !undo_key(surface, key)
        && !ends_recording(surface, key)
    {
        return InputAction::Passthrough(key);
    }

    // Non-pass-through: Ctrl+Q closes, unless the surface gives it to the
    // engine as blockwise visual mode (#6585 S12).
    if !ctrl_o
        && !config.pass_through_unhandled
        && key.code == KeyCode::Char('q')
        && key.modifiers == KeyModifiers::CONTROL
        && !config.vim_caps.has(vim_textarea::VimCap::VisualBlock)
    {
        return InputAction::Close;
    }

    // Delegate to shared vim normal-mode handler
    let lines_snapshot: Vec<String> = surface.textarea.lines().to_vec();
    let ctx = crate::vim_textarea::FileEditorCtx {
        indent_style: crate::types::IndentStyle::default(),
        lines: &lines_snapshot,
        wrap_width: Some(surface.wrap_width.get()),
        caps: config.vim_caps,
    };
    let action = vim_textarea::handle_vim_normal(
        &mut surface.textarea,
        &mut surface.vim_state,
        key,
        Some(&ctx),
    );

    if ctrl_o {
        after_ctrl_o_command(surface, action);
        if action != vim_textarea::VimAction::EnteredInsert {
            return InputAction::Consumed;
        }
    }

    match action {
        vim_textarea::VimAction::EnteredInsert => {
            surface.mode = PopupMode::Insert;
            surface.vim_state.begin_insert();
            update_suggestions(surface, config.available_commands, config.working_dir);
            InputAction::Consumed
        }
        vim_textarea::VimAction::Consumed => InputAction::Consumed,
        vim_textarea::VimAction::Unhandled => {
            if config.pass_through_unhandled {
                InputAction::Passthrough(key)
            } else {
                InputAction::Consumed
            }
        }
    }
}

/// Update suggestion visibility and filtering based on current textarea content.
///
/// Checks `/` command trigger first (takes priority), then `@` file trigger.
fn update_suggestions(
    surface: &mut InputSurface,
    commands: &[CommandSuggestion],
    working_dir: Option<&Path>,
) {
    // Try slash-command first (line must start with `/`)
    if let Some(query) = suggestions::extract_slash_query(&surface.textarea) {
        let scored = suggestions::filter_suggestions(commands, &query);
        surface.filtered_indices = scored.into_iter().map(|s| s.index).collect();
        surface.selected_suggestion = 0;
        surface.suggestions_visible = !surface.filtered_indices.is_empty();
        surface.suggestion_mode = SuggestionMode::Command;
        return;
    }

    // Try `@` file trigger (requires working_dir)
    if let Some(query) = suggestions::extract_at_query(&surface.textarea)
        && let Some(dir) = working_dir
    {
        // Populate file list on first trigger (cleared when suggestions dismiss)
        if surface.file_paths.is_empty() {
            surface.file_paths = crate::file_utils::walk_files(dir, false)
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
        }

        let scored = suggestions::filter_file_suggestions(&surface.file_paths, &query, 7);
        surface.filtered_indices = scored.into_iter().map(|s| s.index).collect();
        surface.selected_suggestion = 0;
        surface.suggestions_visible = !surface.filtered_indices.is_empty();
        surface.suggestion_mode = SuggestionMode::File;
        return;
    }

    // No trigger active — clear all suggestion state
    surface.suggestions_visible = false;
    surface.filtered_indices.clear();
    surface.selected_suggestion = 0;
    surface.suggestion_mode = SuggestionMode::None;
    surface.file_paths.clear();
}

/// Move the suggestion selection up or down (wrapping).
fn move_suggestion_selection(surface: &mut InputSurface, delta: i32) {
    let len = surface.filtered_indices.len();
    if len == 0 {
        return;
    }
    let new = (surface.selected_suggestion as i32 + delta).rem_euclid(len as i32);
    surface.selected_suggestion = new as usize;
}

/// Accept the currently selected suggestion.
///
/// In Command mode: replaces the entire line with `/{command} {after_cursor}`.
/// In File mode: replaces only the `@query` segment with `@path `.
fn accept_suggestion(
    surface: &mut InputSurface,
    commands: &[CommandSuggestion],
    _working_dir: Option<&Path>,
) {
    if surface.filtered_indices.is_empty() {
        return;
    }

    let idx = surface.filtered_indices[surface.selected_suggestion];

    match surface.suggestion_mode {
        SuggestionMode::Command => {
            let command_name = &commands[idx].name;
            let (row, col) = surface.textarea.cursor_pos();
            let line = surface.textarea.lines()[row].clone();
            // Cursor col is a char index; convert to bytes before slicing.
            let byte_col = crate::suggestions::byte_offset_of_col(&line, col);
            let after_cursor = &line[byte_col..];
            let new_line = format!("/{command_name} {after_cursor}");
            // CursorMove::Forward steps chars, so count chars (not bytes).
            let new_cursor_col = command_name.chars().count() + 2; // after "/{name} "

            surface.textarea.move_data_cursor(CursorMove::Head);
            surface.textarea.delete_line_by_end();
            surface.textarea.insert_str(&new_line);

            surface.textarea.move_data_cursor(CursorMove::Head);
            for _ in 0..new_cursor_col {
                surface.textarea.move_data_cursor(CursorMove::Forward);
            }
        }
        SuggestionMode::File => {
            let file_path = surface.file_paths[idx].clone();
            let (row, col) = surface.textarea.cursor_pos();
            let line = surface.textarea.lines()[row].clone();
            // Cursor col is a char index; convert to bytes before slicing.
            let byte_col = crate::suggestions::byte_offset_of_col(&line, col);
            let before_cursor = &line[..byte_col];

            // Find the `@` trigger position (scan backward; `at_pos` is a
            // byte index from `rfind`, so byte slicing with it is safe)
            if let Some(at_pos) = before_cursor.rfind('@') {
                let before_at = &line[..at_pos];
                let after_cursor = &line[byte_col..];
                let new_line = format!("{before_at}@{file_path} {after_cursor}");
                // CursorMove::Forward steps chars, so count chars (not bytes).
                let new_cursor_col = before_at.chars().count() + 1 + file_path.chars().count() + 1; // after "@path "

                surface.textarea.move_data_cursor(CursorMove::Head);
                surface.textarea.delete_line_by_end();
                surface.textarea.insert_str(&new_line);

                surface.textarea.move_data_cursor(CursorMove::Head);
                for _ in 0..new_cursor_col {
                    surface.textarea.move_data_cursor(CursorMove::Forward);
                }
            }
        }
        SuggestionMode::None => {}
    }

    // Dismiss suggestions and clear file cache for next trigger
    surface.suggestions_visible = false;
    surface.filtered_indices.clear();
    surface.selected_suggestion = 0;
    surface.suggestion_mode = SuggestionMode::None;
    surface.file_paths.clear();
}

/// Longest non-blank line (in columns) a paste may have and still be read as
/// dictation pre-wrap.
const DICTATION_MAX_COLS: usize = 40;
/// How far a non-final line may fall short of the longest line.
const DICTATION_RAGGED_COLS: usize = 8;
/// Fewest non-blank lines that make a paste look like wrapped prose.
const DICTATION_MIN_LINES: usize = 3;

/// Whether a line opens a list item, quote or code block.
fn starts_with_structure_marker(line: &str) -> bool {
    if line.starts_with('\t') || line.starts_with("  ") || line.starts_with("```") {
        return true;
    }
    if line.starts_with(['-', '*', '+', '>']) {
        return true;
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && line[digits..].starts_with(['.', ')'])
}

/// Whether the paste has the shape of a dictation tool's fixed-column
/// pre-wrap (#6591): at least [`DICTATION_MIN_LINES`] non-blank lines, each at
/// most [`DICTATION_MAX_COLS`] wide, every line but the last within
/// [`DICTATION_RAGGED_COLS`] of the longest, no list, quote or code marker, and
/// no line before the last ending a sentence, clause or bracket.
fn looks_like_dictation_wrap(text: &str) -> bool {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() < DICTATION_MIN_LINES {
        return false;
    }
    let widths: Vec<usize> = lines.iter().map(|l| l.chars().count()).collect();
    let longest = widths.iter().copied().max().unwrap_or(0);
    if longest > DICTATION_MAX_COLS {
        return false;
    }
    let last = lines.len() - 1;
    lines.iter().enumerate().all(|(i, line)| {
        if starts_with_structure_marker(line) {
            return false;
        }
        if i == last {
            return true;
        }
        longest - widths[i] <= DICTATION_RAGGED_COLS
            && !line
                .trim_end()
                .ends_with(['.', '!', '?', ':', ';', ')', ']', '}'])
    })
}

/// Normalize pasted text. A paste keeps every newline exactly as copied, so
/// lists, code, logs and addresses survive (#6582, #6591). The one exception
/// is text shaped like dictation pre-wrap (see [`looks_like_dictation_wrap`]),
/// where single `\n` boundaries become spaces.
///
/// When the paste is joined:
/// - `\n\n` (or more) → preserved as paragraph break (collapsed to `\n\n`)
/// - Single `\n` between non-empty content → replaced with space
/// - Leading/trailing whitespace on lines is preserved
pub fn normalize_pasted_text(text: &str) -> String {
    if !text.contains('\n') || !looks_like_dictation_wrap(text) {
        return text.to_string();
    }
    flatten_pasted_text(text)
}

/// Join every single `\n` of `text` into a space (paragraph breaks survive as
/// `\n\n`), with no shape check. For destinations that hold one line, where a
/// newline cannot be kept anyway.
pub fn flatten_pasted_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\n' {
            // Count consecutive newlines
            let mut newline_count = 1;
            while chars.peek() == Some(&'\n') {
                newline_count += 1;
                chars.next();
            }

            if newline_count >= 2 {
                // Paragraph break — preserve as double newline
                result.push('\n');
                result.push('\n');
            } else {
                // Single newline — replace with space (unless at start/end)
                if !result.is_empty() && chars.peek().is_some() {
                    result.push(' ');
                }
            }
        } else {
            result.push(ch);
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn attachments_stay_out_of_the_text_and_remove_in_order() {
        let mut surface = InputSurface::new_insert_with_content(vec!["draft".to_string()]);
        for name in ["a", "b", "c"] {
            surface.add_attachment(PathBuf::from(format!("/nonexistent/paste/{name}.png")));
        }
        assert_eq!(surface.content(), "draft", "no path token in the text");
        assert!(surface.remove_attachment(1));
        let left: Vec<_> = surface
            .attachments
            .iter()
            .map(|a| a.path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            ["/nonexistent/paste/a.png", "/nonexistent/paste/c.png"]
        );
        assert!(!surface.remove_attachment(5));
        assert_eq!(
            surface.compose_with_attachments("draft"),
            "draft @/nonexistent/paste/a.png @/nonexistent/paste/c.png"
        );
        surface.clear();
        assert!(surface.attachments.is_empty());
        assert_eq!(surface.compose_with_attachments("plain"), "plain");
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn shift_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::SHIFT)
    }

    fn passthrough_config() -> InputSurfaceConfig<'static> {
        InputSurfaceConfig {
            pass_through_unhandled: true,
            available_commands: &[],
            working_dir: None,
            submit_on_enter: true,
            standard_editing: false,
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::SessionInputBar,
            ),
        }
    }

    fn overlay_config() -> InputSurfaceConfig<'static> {
        InputSurfaceConfig {
            pass_through_unhandled: false,
            available_commands: &[],
            working_dir: None,
            submit_on_enter: true,
            standard_editing: false,
            vim_caps: crate::vim_textarea::VimCaps::ALL,
        }
    }

    /// Legacy config for explicit `submit_on_enter == false` test coverage.
    fn legacy_config() -> InputSurfaceConfig<'static> {
        InputSurfaceConfig {
            pass_through_unhandled: false,
            available_commands: &[],
            working_dir: None,
            submit_on_enter: false,
            standard_editing: false,
            vim_caps: crate::vim_textarea::VimCaps::ALL,
        }
    }

    #[test]
    fn test_insert_mode_text_produces_consumed() {
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        let result = handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(surface.textarea.lines(), &["h"]);
    }

    #[test]
    fn test_ctrl_enter_produces_submit() {
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        // Type some text first
        handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        handle_key(&mut surface, key(KeyCode::Char('i')), &config);

        let result = handle_key(&mut surface, ctrl_key(KeyCode::Enter), &config);
        match result {
            InputAction::Submit(content) => assert_eq!(content, "hi"),
            other => panic!("Expected Submit, got {:?}", other),
        }
    }

    #[test]
    fn test_ctrl_enter_empty_produces_submit_empty() {
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        let result = handle_key(&mut surface, ctrl_key(KeyCode::Enter), &config);
        match result {
            InputAction::Submit(content) => assert!(content.is_empty()),
            other => panic!("Expected Submit with empty content, got {:?}", other),
        }
    }

    #[test]
    fn test_normal_mode_ctrl_q_overlay_produces_close() {
        let mut surface = InputSurface::default(); // starts in Normal mode
        // A prompt overlay's Ctrl-Q closes it: its caps leave CTRL-Q off.
        let config = InputSurfaceConfig {
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::PromptOverlay,
            ),
            ..overlay_config()
        };
        let result = handle_key(&mut surface, ctrl_key(KeyCode::Char('q')), &config);
        assert!(matches!(result, InputAction::Close));
    }

    /// Where Ctrl-Q closes nothing, normal-mode CTRL-Q starts blockwise
    /// visual mode (#6585 S12).
    #[test]
    fn test_normal_mode_ctrl_q_starts_a_block_with_the_block_cap() {
        let mut surface = InputSurface::default();
        *surface.textarea = ratatui_textarea::TextArea::new(vec!["ab".into(), "cd".into()]);
        let config = InputSurfaceConfig {
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::FileViewer,
            ),
            ..overlay_config()
        };
        let result = handle_key(&mut surface, ctrl_key(KeyCode::Char('q')), &config);
        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(
            surface.vim_state.visual,
            Some(crate::vim_textarea::VisualMode::Block)
        );
    }

    #[test]
    fn test_insert_mode_ctrl_q_overlay_produces_close() {
        let mut surface = InputSurface::new_insert(); // starts in Insert mode
        // A prompt overlay's Ctrl-Q closes it: its caps leave CTRL-Q off.
        let config = InputSurfaceConfig {
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::PromptOverlay,
            ),
            ..overlay_config()
        };
        let result = handle_key(&mut surface, ctrl_key(KeyCode::Char('q')), &config);
        assert!(matches!(result, InputAction::Close));
    }

    /// Where Ctrl-Q closes nothing (the file viewer), insert-mode CTRL-Q
    /// inserts the next key literally (#6585 S10).
    #[test]
    fn test_insert_mode_ctrl_q_inserts_literally_with_the_literal_cap() {
        let mut surface = InputSurface::new_insert();
        let config = InputSurfaceConfig {
            vim_caps: crate::vim_textarea::VimCaps::for_surface(
                crate::vim_textarea::VimSurface::FileViewer,
            ),
            ..overlay_config()
        };
        for k in [ctrl_key(KeyCode::Char('q')), key(KeyCode::Tab)] {
            assert!(matches!(
                handle_key(&mut surface, k, &config),
                InputAction::Consumed
            ));
        }
        assert_eq!(surface.content(), "\t");
    }

    /// The input bar passes normal-mode keys through on an empty draft, but
    /// not the one command after insert-mode CTRL-O (#6585 S10).
    #[test]
    fn test_ctrl_o_command_stays_with_the_input_bar_and_resumes_insert() {
        let mut surface = InputSurface::new_insert();
        let config = passthrough_config();
        let result = handle_key(&mut surface, ctrl_key(KeyCode::Char('o')), &config);
        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(surface.mode, PopupMode::Normal);
        let result = handle_key(&mut surface, key(KeyCode::Char('l')), &config);
        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(surface.mode, PopupMode::Insert);
        for k in [
            key(KeyCode::Char('a')),
            key(KeyCode::Char('b')),
            ctrl_key(KeyCode::Char('o')),
            key(KeyCode::Char('0')),
            key(KeyCode::Char('x')),
        ] {
            handle_key(&mut surface, k, &config);
        }
        assert_eq!(surface.content(), "xab");
        assert_eq!(surface.mode, PopupMode::Insert);
    }

    #[test]
    fn test_insert_mode_ctrl_q_passthrough_does_not_close() {
        // The session input bar is pass-through: Ctrl+Q must not close it.
        let mut surface = InputSurface::new_insert_with_content(vec!["draft".to_string()]);
        let config = passthrough_config();
        let result = handle_key(&mut surface, ctrl_key(KeyCode::Char('q')), &config);
        assert!(!matches!(result, InputAction::Close));
    }

    #[test]
    fn test_normal_mode_empty_passthrough_returns_passthrough() {
        let mut surface = InputSurface::default(); // Normal mode, empty
        let config = passthrough_config();
        let result = handle_key(&mut surface, key(KeyCode::Char('j')), &config);
        assert!(matches!(result, InputAction::Passthrough(_)));
    }

    /// #6585 S11: in the input bar a draft records a macro with `q`; the `q`
    /// that ends it stays in the bar even once the draft is empty, and a key
    /// the bar passed to the session view is not recorded or replayed.
    #[test]
    fn input_bar_records_a_macro_and_ends_it_on_an_empty_draft() {
        crate::vim_textarea::clear_registers();
        let mut surface = InputSurface::new_insert();
        let config = passthrough_config();
        for k in [
            key(KeyCode::Char('a')),
            key(KeyCode::Char('b')),
            key(KeyCode::Esc),
        ] {
            handle_key(&mut surface, k, &config);
        }
        for c in "qadd".chars() {
            let action = handle_key(&mut surface, key(KeyCode::Char(c)), &config);
            assert!(matches!(action, InputAction::Consumed), "{c}");
        }
        assert_eq!(surface.vim_state.macros.recording(), Some('a'));
        assert!(!surface.has_content());
        // An empty draft passes keys to the session view, except this `q`.
        let passed = handle_key(&mut surface, key(KeyCode::Char('j')), &config);
        assert!(matches!(passed, InputAction::Passthrough(_)));
        let action = handle_key(&mut surface, key(KeyCode::Char('q')), &config);
        assert!(matches!(action, InputAction::Consumed));
        assert_eq!(surface.vim_state.macros.recording(), None);
        let reg = crate::vim_textarea::read_register('a').map(|r| r.text());
        assert_eq!(reg.as_deref(), Some("dd"));
        // `@a` replays the keys through the bar: `dd` on a new draft.
        surface.insert_pasted_text("one\ntwo");
        handle_key(&mut surface, key(KeyCode::Esc), &config);
        handle_key(&mut surface, key(KeyCode::Char('@')), &config);
        handle_key(&mut surface, key(KeyCode::Char('a')), &config);
        assert_eq!(surface.content(), "one");
    }

    #[test]
    fn test_normal_mode_with_content_unhandled_passthrough() {
        let mut surface = InputSurface::new_insert();
        let config = passthrough_config();
        // Type content, then go to normal mode
        handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        handle_key(&mut surface, key(KeyCode::Esc), &config);
        assert_eq!(surface.mode, PopupMode::Normal);

        // 'K' is unhandled by vim handler → Passthrough in passthrough mode
        let result = handle_key(&mut surface, key(KeyCode::Char('K')), &config);
        assert!(matches!(result, InputAction::Passthrough(_)));
    }

    #[test]
    fn test_overlay_unhandled_key_consumed() {
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        // Type content, then go to normal mode
        handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        handle_key(&mut surface, key(KeyCode::Esc), &config);

        // A key that vim doesn't handle → Consumed (not passthrough) in overlay mode
        let result = handle_key(&mut surface, key(KeyCode::Char('z')), &config);
        assert!(matches!(result, InputAction::Consumed));
    }

    #[test]
    fn test_esc_in_insert_switches_to_normal() {
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        let result = handle_key(&mut surface, key(KeyCode::Esc), &config);
        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(surface.mode, PopupMode::Normal);
    }

    #[test]
    fn test_insert_up_down_passthrough_mode() {
        let mut surface = InputSurface::new_insert();
        let config = passthrough_config();
        let result = handle_key(&mut surface, key(KeyCode::Up), &config);
        assert!(matches!(result, InputAction::Passthrough(_)));
        let result = handle_key(&mut surface, key(KeyCode::Down), &config);
        assert!(matches!(result, InputAction::Passthrough(_)));
    }

    #[test]
    fn test_correction_preview_accept() {
        let mut surface = InputSurface::new_insert();
        surface.mode = PopupMode::Normal;
        surface.corrected_preview = Some("corrected text".to_string());

        let config = overlay_config();
        let result = handle_key(&mut surface, key(KeyCode::Char('a')), &config);
        assert!(matches!(result, InputAction::Consumed));
        assert!(surface.corrected_preview.is_none());
        assert_eq!(surface.textarea.lines(), &["corrected text"]);
        assert_eq!(surface.mode, PopupMode::Insert);
    }

    #[test]
    fn test_correction_preview_discard() {
        let mut surface = InputSurface::default();
        surface.corrected_preview = Some("corrected".to_string());

        let config = overlay_config();
        let result = handle_key(&mut surface, key(KeyCode::Char('d')), &config);
        assert!(matches!(result, InputAction::Consumed));
        assert!(surface.corrected_preview.is_none());
    }

    #[test]
    fn test_clarify_preview_no_accept() {
        let mut surface = InputSurface::default();
        surface.corrected_preview = Some("CLARIFY: what do you mean?".to_string());

        let config = overlay_config();
        // 'a' should NOT accept a CLARIFY preview
        let _result = handle_key(&mut surface, key(KeyCode::Char('a')), &config);
        // 'a' falls through (CLARIFY blocks accept), then vim handler processes it
        assert!(surface.corrected_preview.is_some()); // Still set (not accepted)
    }

    #[test]
    fn test_clear_resets_state() {
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        handle_key(&mut surface, key(KeyCode::Char('x')), &config);
        surface.correction_in_flight = true;

        surface.clear();
        assert_eq!(surface.mode, PopupMode::Normal);
        assert_eq!(surface.textarea.lines(), &[""]);
        assert!(!surface.suggestions_visible);
    }

    #[test]
    fn test_content_helpers() {
        let mut surface = InputSurface::new_insert();
        assert!(!surface.has_content());
        assert_eq!(surface.content_trimmed(), "");

        let config = overlay_config();
        handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        handle_key(&mut surface, key(KeyCode::Char('i')), &config);
        assert!(surface.has_content());
        assert_eq!(surface.content_trimmed(), "hi");
    }

    #[test]
    fn test_enter_insert_styles() {
        // Test `i` — cursor stays
        let mut surface = InputSurface::default();
        surface.enter_insert(InsertStyle::Insert);
        assert_eq!(surface.mode, PopupMode::Insert);

        // Test `a` — cursor moves forward
        let mut surface = InputSurface::default();
        surface.enter_insert(InsertStyle::Append);
        assert_eq!(surface.mode, PopupMode::Insert);

        // Test `o` — new line below
        let mut surface = InputSurface::default();
        surface.enter_insert(InsertStyle::OpenBelow);
        assert_eq!(surface.mode, PopupMode::Insert);

        // Test `O` — new line above
        let mut surface = InputSurface::default();
        surface.enter_insert(InsertStyle::OpenAbove);
        assert_eq!(surface.mode, PopupMode::Insert);
    }

    // ── Auto-wrap tests ──────────────────────────────────────────────

    #[test]
    fn test_normalize_pasted_text_no_newlines() {
        assert_eq!(normalize_pasted_text("hello world"), "hello world");
    }

    #[test]
    fn test_normalize_pasted_text_single_newlines_become_spaces() {
        assert_eq!(
            normalize_pasted_text("hello\nworld\nfoo"),
            "hello world foo"
        );
    }

    #[test]
    fn test_normalize_pasted_text_double_newlines_preserved() {
        assert_eq!(
            normalize_pasted_text("paragraph one\n\nparagraph two"),
            "paragraph one\n\nparagraph two"
        );
    }

    #[test]
    fn test_normalize_pasted_text_mixed() {
        assert_eq!(
            normalize_pasted_text("line one\nline two\n\nnew paragraph\nmore text"),
            "line one line two\n\nnew paragraph more text"
        );
    }

    #[test]
    fn test_normalize_dictation_wrap_collapses_triple_newlines_to_paragraph_break() {
        assert_eq!(
            normalize_pasted_text("first part of\nthe note\n\n\nsecond part of\nthe note"),
            "first part of the note\n\nsecond part of the note"
        );
    }

    #[test]
    fn test_normalize_dictation_wrap_drops_edge_newlines() {
        assert_eq!(
            normalize_pasted_text("\nthis is some\nwrapped words\nfrom dictation\n"),
            "this is some wrapped words from dictation"
        );
    }

    #[test]
    fn test_normalize_keeps_short_trailing_and_leading_newline() {
        assert_eq!(normalize_pasted_text("hello\n"), "hello\n");
        assert_eq!(normalize_pasted_text("\nhello"), "\nhello");
    }

    #[test]
    fn test_normalize_keeps_two_lines_exactly() {
        assert_eq!(normalize_pasted_text("a\nb"), "a\nb");
        assert_eq!(normalize_pasted_text("a\n\n\nb"), "a\n\n\nb");
    }

    #[test]
    fn test_normalize_keeps_bulleted_list_exactly() {
        let list = "- first item\n- second item\n- third item";
        assert_eq!(normalize_pasted_text(list), list);
        let numbered = "1. one\n2. two\n3. three";
        assert_eq!(normalize_pasted_text(numbered), numbered);
        let paren = "1) one\n2) two\n3) three";
        assert_eq!(normalize_pasted_text(paren), paren);
    }

    #[test]
    fn test_normalize_keeps_code_block_exactly() {
        let code = "```\nlet x = 1;\nlet y = 2;\n```";
        assert_eq!(normalize_pasted_text(code), code);
        let indented = "fn main() {\n    run();\n}";
        assert_eq!(normalize_pasted_text(indented), indented);
    }

    #[test]
    fn test_normalize_keeps_log_excerpt_exactly() {
        let log = "INFO starting up\nWARN disk at 91%\nERROR write failed: ENOSPC\nINFO retrying";
        assert_eq!(normalize_pasted_text(log), log);
    }

    #[test]
    fn test_normalize_keeps_two_line_address_exactly() {
        let address = "12 Example Street\nSpringfield 12345";
        assert_eq!(normalize_pasted_text(address), address);
        let three = "Jane Doe\n12 Example Street\nSpringfield 12345.";
        assert_eq!(normalize_pasted_text(three), three);
    }

    #[test]
    fn test_normalize_keeps_long_lines_exactly() {
        let long = "this line is clearly longer than forty columns wide\nsecond\nthird";
        assert_eq!(normalize_pasted_text(long), long);
    }

    #[test]
    fn test_normalize_dictation_style_text() {
        // Simulates dictation agent wrapping at ~25 chars
        let dictation = "This is a bug that\nhappened earlier and I was\nwaiting for it to happen\nso I could show the\nreplication via image.";
        let expected = "This is a bug that happened earlier and I was waiting for it to happen so I could show the replication via image.";
        assert_eq!(normalize_pasted_text(dictation), expected);
    }

    // ── content_for_send tests ──────────────────────────────────────

    #[test]
    fn test_content_for_send_keeps_every_newline_and_blank_line_as_typed() {
        // #6582: wrapping is visual only (`compute_visual_lines`), so the buffer
        // holds exactly what the operator typed. A send keeps every newline,
        // blank-line run and inner space byte-identical.
        let typed = vec![
            "first paragraph, line one".to_string(),
            "line two  with a double space".to_string(),
            "".to_string(),
            "second paragraph".to_string(),
            "".to_string(),
            "".to_string(),
            "    indented after two blank lines".to_string(),
        ];
        let surface = InputSurface::new_insert_with_content(typed.clone());
        assert_eq!(surface.content_for_send(), typed.join("\n"));
    }

    #[test]
    fn test_content_for_send_trims_only_trailing_whitespace() {
        let surface = InputSurface::new_insert_with_content(vec![
            "  keep my leading spaces".to_string(),
            "".to_string(),
            "tail \t".to_string(),
            "".to_string(),
            "  ".to_string(),
        ]);
        assert_eq!(
            surface.content_for_send(),
            "  keep my leading spaces\n\ntail"
        );
    }

    #[test]
    fn test_content_for_send_whitespace_only_is_empty() {
        let surface = InputSurface::new_insert_with_content(vec!["  ".to_string(), "".to_string()]);
        assert_eq!(surface.content_for_send(), "");
    }

    #[test]
    fn test_content_for_send_preserves_paragraph_breaks() {
        // Double newlines (blank lines) are intentional paragraph breaks.
        let surface = InputSurface::new_insert_with_content(vec![
            "paragraph one".to_string(),
            "".to_string(),
            "paragraph two".to_string(),
        ]);
        assert_eq!(surface.content_for_send(), "paragraph one\n\nparagraph two");
    }

    #[test]
    fn test_content_for_send_empty() {
        let surface = InputSurface::new_insert();
        assert_eq!(surface.content_for_send(), "");
    }

    #[test]
    fn test_content_for_send_single_line() {
        let surface = InputSurface::new_insert_with_content(vec!["no wrapping here".to_string()]);
        assert_eq!(surface.content_for_send(), "no wrapping here");
    }

    // -- RSI-026: submit_on_enter dual-mode coverage --------------------------

    #[test]
    fn test_plain_enter_submits_when_submit_on_enter_true() {
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        handle_key(&mut surface, key(KeyCode::Char('i')), &config);

        let result = handle_key(&mut surface, key(KeyCode::Enter), &config);
        match result {
            InputAction::Submit(content) => assert_eq!(content, "hi"),
            other => panic!("Expected Submit, got {:?}", other),
        }
    }

    #[test]
    fn test_typed_multi_paragraph_message_submits_byte_identical() {
        // #6582 round trip at the submit boundary: keys in, `Submit` text out.
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        let message = "Paragraph one,\nsecond line.\n\nParagraph two.\n\n\nParagraph three.";
        for ch in message.chars() {
            if ch == '\n' {
                handle_key(&mut surface, shift_key(KeyCode::Enter), &config);
            } else {
                handle_key(&mut surface, key(KeyCode::Char(ch)), &config);
            }
        }
        // Trailing whitespace at the very end is the only thing trimmed.
        for _ in 0..2 {
            handle_key(&mut surface, shift_key(KeyCode::Enter), &config);
        }
        match handle_key(&mut surface, key(KeyCode::Enter), &config) {
            InputAction::Submit(content) => assert_eq!(content, message),
            other => panic!("Expected Submit, got {:?}", other),
        }
    }

    #[test]
    fn test_shift_enter_inserts_newline_when_submit_on_enter_true() {
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        handle_key(&mut surface, key(KeyCode::Char('a')), &config);
        handle_key(&mut surface, shift_key(KeyCode::Enter), &config);
        handle_key(&mut surface, key(KeyCode::Char('b')), &config);

        // Shift+Enter should NOT submit; it falls through to the textarea,
        // which inserts a literal newline.
        assert_eq!(surface.mode, PopupMode::Insert);
        assert_eq!(surface.textarea.lines(), &["a", "b"]);
    }

    #[test]
    fn test_plain_enter_inserts_newline_when_submit_on_enter_false() {
        let mut surface = InputSurface::new_insert();
        let config = legacy_config();
        handle_key(&mut surface, key(KeyCode::Char('a')), &config);
        let result = handle_key(&mut surface, key(KeyCode::Enter), &config);
        handle_key(&mut surface, key(KeyCode::Char('b')), &config);

        // Plain Enter in legacy mode produces Consumed + newline insertion.
        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(surface.mode, PopupMode::Insert);
        assert_eq!(surface.textarea.lines(), &["a", "b"]);
    }

    #[test]
    fn test_ctrl_enter_still_submits_when_submit_on_enter_false() {
        let mut surface = InputSurface::new_insert();
        let config = legacy_config();
        handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        handle_key(&mut surface, key(KeyCode::Char('i')), &config);

        let result = handle_key(&mut surface, ctrl_key(KeyCode::Enter), &config);
        match result {
            InputAction::Submit(content) => assert_eq!(content, "hi"),
            other => panic!("Expected Submit in legacy mode, got {:?}", other),
        }
    }

    #[test]
    fn test_suggestion_popup_enter_submits_when_submit_on_enter_true() {
        let mut surface = InputSurface::new_insert();
        surface.suggestions_visible = true;
        surface.selected_suggestion = 0;

        let config = overlay_config();
        let result = handle_key(&mut surface, key(KeyCode::Enter), &config);

        match result {
            InputAction::Submit(content) => assert!(content.is_empty()),
            other => panic!("Expected Submit, got {:?}", other),
        }
    }

    #[test]
    fn test_suggestion_popup_tab_still_accepts_when_submit_on_enter_true() {
        let mut surface = InputSurface::new_insert();
        surface.suggestions_visible = true;

        let commands = vec![CommandSuggestion {
            name: "debug".to_string(),
            description: "Debug command".to_string(),
            source: suggestions::CommandSource::CustomCommand,
        }];
        let config = InputSurfaceConfig {
            pass_through_unhandled: false,
            available_commands: &commands,
            working_dir: None,
            submit_on_enter: true,
            standard_editing: false,
            vim_caps: crate::vim_textarea::VimCaps::ALL,
        };

        handle_key(&mut surface, key(KeyCode::Char('/')), &config);
        assert!(surface.suggestions_visible);

        let result = handle_key(&mut surface, key(KeyCode::Tab), &config);

        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(surface.content(), "/debug ");
        assert!(!surface.suggestions_visible);
    }

    #[test]
    fn test_plain_enter_in_normal_mode_does_not_submit() {
        // The new submit branch is gated on PopupMode::Insert only. In
        // normal mode plain Enter must not submit (preserves vim semantics).
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        // Type some content then exit to normal mode.
        handle_key(&mut surface, key(KeyCode::Char('h')), &config);
        handle_key(&mut surface, key(KeyCode::Esc), &config);
        assert_eq!(surface.mode, PopupMode::Normal);

        let result = handle_key(&mut surface, key(KeyCode::Enter), &config);
        // Normal-mode plain Enter is not the submit path. It must not
        // produce InputAction::Submit. (Exact action is normal-mode dependent
        // — typically Consumed or Passthrough.)
        assert!(!matches!(result, InputAction::Submit(_)));
    }

    // -- Multibyte regression tests (char cursor col vs byte index) ----------
    // Pre-fix, accept_suggestion and the suggestion extractors sliced lines
    // with the char-based cursor column used as a byte index, panicking
    // mid-char on multibyte content (the paste-crash trigger).

    #[test]
    fn test_accept_suggestion_command_arm_multibyte() {
        let mut surface = InputSurface::new_insert();
        surface.textarea.insert_str("/dé ✨tail");
        // Cursor after "é" (char col 3) — multibyte before AND after cursor.
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 3));

        let commands = vec![CommandSuggestion {
            name: "debug".to_string(),
            description: "Debug command".to_string(),
            source: suggestions::CommandSource::CustomCommand,
        }];
        surface.suggestion_mode = SuggestionMode::Command;
        surface.filtered_indices = vec![0];
        surface.selected_suggestion = 0;
        surface.suggestions_visible = true;

        accept_suggestion(&mut surface, &commands, None);

        assert_eq!(surface.textarea.lines(), &["/debug  ✨tail"]);
        // Cursor sits exactly after "/debug " in CHARS (not bytes).
        assert_eq!(surface.textarea.cursor_pos(), (0, 7));
        assert!(!surface.suggestions_visible);
    }

    #[test]
    fn test_accept_suggestion_file_arm_multibyte() {
        let mut surface = InputSurface::new_insert();
        // Multibyte before the `@`, in the query, and in the file path.
        // Pre-fix, `&line[..col]` landed mid-`ï` and panicked.
        surface.textarea.insert_str("héllo @fï✨");

        surface.suggestion_mode = SuggestionMode::File;
        surface.file_paths = vec!["döcs/fïle.md".to_string()];
        surface.filtered_indices = vec![0];
        surface.selected_suggestion = 0;
        surface.suggestions_visible = true;

        accept_suggestion(&mut surface, &[], None);

        assert_eq!(surface.textarea.lines(), &["héllo @döcs/fïle.md "]);
        // "héllo " (6) + "@" (1) + path (12 chars) + " " (1) = char col 20.
        assert_eq!(surface.textarea.cursor_pos(), (0, 20));
        assert!(!surface.suggestions_visible);
    }

    #[test]
    fn test_paste_then_keystroke_slash_multibyte_no_panic() {
        // Mirrors the real paste crash path: insert_pasted_text is enter_insert
        // + insert_str (no suggestion update), then the FIRST
        // keystroke runs update_suggestions → extract_slash_query. Pre-fix,
        // the char cursor col landed mid-`✨` as a byte index and panicked.
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        surface.insert_pasted_text("héllo wörld\n\n/dèploy ✨");

        let result = handle_key(&mut surface, key(KeyCode::Char('x')), &config);

        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(surface.textarea.lines()[2], "/dèploy ✨x");
        // Suggestion state updated (Command trigger recognized; no commands
        // configured so nothing is visible, but the extractor ran cleanly).
        assert_eq!(surface.suggestion_mode, SuggestionMode::Command);
        assert!(!surface.suggestions_visible);
    }

    #[test]
    fn test_paste_then_keystroke_at_multibyte_no_panic() {
        // `@`-trigger variant: pre-fix, extract_at_query's
        // `&line[..end]` landed mid-`✨` and panicked on the first
        // keystroke after the paste.
        let mut surface = InputSurface::new_insert();
        let config = overlay_config();
        surface.insert_pasted_text("héllo wörld\n\nsée @fi✨");

        let result = handle_key(&mut surface, key(KeyCode::Char('x')), &config);

        assert!(matches!(result, InputAction::Consumed));
        assert_eq!(surface.textarea.lines()[2], "sée @fi✨x");
        // No working_dir configured, so the file trigger clears state — the
        // regression is that the extractor no longer panics getting here.
        assert_eq!(surface.suggestion_mode, SuggestionMode::None);
        assert!(!surface.suggestions_visible);
    }

    #[test]
    fn pasted_text_is_literal_and_enters_insert_mode() {
        let mut surface = InputSurface::default();
        let pasted = r#"q / @ $ ` \ " ' [] {}"#;

        surface.insert_pasted_text(pasted);

        assert_eq!(surface.mode, PopupMode::Insert);
        assert_eq!(surface.content(), pasted);
        // The paste is the text of an insert change `.` can repeat.
        let rec = surface
            .vim_state
            .recording_change
            .as_ref()
            .expect("recording");
        assert!(rec.inserting);
        assert_eq!(
            rec.insert,
            vec![crate::vim_textarea::InsertPiece::Replace {
                back: 0,
                text: pasted.to_string()
            }]
        );
    }

    #[test]
    fn at_rest_with_a_draft_the_input_bar_passes_a_control_chord_of_a_command_letter_to_its_owner()
    {
        for (name, character) in [
            ("Ctrl-S", 's'),
            ("Ctrl-F", 'f'),
            ("Ctrl-T", 't'),
            ("Ctrl-I", 'i'),
            ("Ctrl-O", 'o'),
            ("Ctrl-G", 'g'),
        ] {
            let mut surface = InputSurface::new_insert_with_content(vec!["abc def".to_string()]);
            surface.mode = PopupMode::Normal;
            let config = passthrough_config();
            let result = handle_key(&mut surface, ctrl_key(KeyCode::Char(character)), &config);
            assert!(
                matches!(result, InputAction::Passthrough(_)),
                "{name}: the engine has no command for the chord, so the bar's owner gets the key"
            );
            assert_eq!(
                surface.content(),
                "abc def",
                "{name}: the draft is as it was"
            );
            assert_eq!(surface.mode, PopupMode::Normal, "{name}: no mode changes");
            assert!(
                surface.vim_state.is_idle(),
                "{name}: the engine waits for no further key"
            );
        }
    }

    #[test]
    fn alt_x_deletes_nothing_and_alt_r_starts_no_replace_at_rest_and_the_input_bar_hands_both_to_its_owner()
     {
        let alt = |character: char| KeyEvent::new(KeyCode::Char(character), KeyModifiers::ALT);
        for (name, character) in [("Alt-x", 'x'), ("Alt-r", 'r')] {
            let mut bar = InputSurface::new_insert_with_content(vec!["abc def".to_string()]);
            bar.mode = PopupMode::Normal;
            let result = handle_key(&mut bar, alt(character), &passthrough_config());
            assert!(
                matches!(result, InputAction::Passthrough(_)),
                "{name}: the engine has no command for the chord, so the bar's owner gets the key"
            );
            assert_eq!(bar.content(), "abc def", "{name}: the draft is as it was");
            assert!(
                bar.vim_state.is_idle() && !bar.vim_state.pending_replace,
                "{name}: the engine waits for no further key"
            );
            handle_key(&mut bar, key(KeyCode::Char('l')), &passthrough_config());
            assert_eq!(
                bar.content(),
                "abc def",
                "{name}: the next key is a command of its own and replaces no character"
            );

            let mut editor = InputSurface::new_insert_with_content(vec!["abc def".to_string()]);
            editor.mode = PopupMode::Normal;
            let result = handle_key(&mut editor, alt(character), &overlay_config());
            assert!(
                matches!(result, InputAction::Consumed),
                "{name}: a surface that passes nothing on takes the key"
            );
            assert_eq!(
                (editor.content().as_str(), editor.mode),
                ("abc def", PopupMode::Normal),
                "{name}: and does nothing with it"
            );
            assert!(
                editor.vim_state.is_idle() && !editor.vim_state.pending_replace,
                "{name}: no replace waits for its character"
            );
        }

        let mut bar = InputSurface::new_insert_with_content(vec!["abc def".to_string()]);
        bar.mode = PopupMode::Normal;
        handle_key(&mut bar, key(KeyCode::Char('x')), &passthrough_config());
        handle_key(&mut bar, key(KeyCode::Char('r')), &passthrough_config());
        handle_key(&mut bar, key(KeyCode::Char('z')), &passthrough_config());
        assert_ne!(
            bar.content(),
            "abc def",
            "plain x deletes a character and plain r replaces one, as before"
        );
        assert_eq!(bar.content().chars().count(), 6, "one character is gone");
        assert!(bar.content().contains('z'), "and one was replaced by z");
    }
}
