use super::{EventClock, step_once_with_clock};
use crate::app::App;
use crate::clipboard::ClipboardContent;
use crate::types::Pane;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;

struct SteppedClock(Instant);

impl EventClock for SteppedClock {
    fn now(&self) -> Instant {
        self.0
    }
}

fn one_image_clipboard(paste_dir: &Path) -> ClipboardContent {
    let path = paste_dir.join(format!("{}.png", Uuid::new_v4()));
    ClipboardContent::Image {
        reference: format!("@{} ", path.display()),
        path,
    }
}

struct Composer {
    app: App,
    session_id: Uuid,
    clock: SteppedClock,
}

impl Composer {
    fn with_an_image_on_the_clipboard() -> Self {
        let (mut app, session_id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().expect("focused pane") = Pane::SessionDetail { session_id };
        app.clipboard_reader = one_image_clipboard;
        Self {
            app,
            session_id,
            clock: SteppedClock(Instant::now()),
        }
    }

    async fn key(&mut self, after_ms: u64, kind: KeyEventKind, modifiers: KeyModifiers) {
        self.clock.0 += Duration::from_millis(after_ms);
        let key = KeyEvent::new_with_kind(KeyCode::Char('v'), modifiers, kind);
        step_once_with_clock(&mut self.app, key, &self.clock).await;
    }

    async fn ctrl_v(&mut self, after_ms: u64, kind: KeyEventKind) {
        self.key(after_ms, kind, KeyModifiers::CONTROL).await;
    }

    fn attached_images(&self) -> usize {
        self.app.sessions[&self.session_id]
            .input_bar
            .surface
            .attachments
            .len()
    }
}

#[tokio::test]
async fn a_ctrl_v_released_long_after_the_paste_attaches_one_image() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(120, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 1);
}

#[tokio::test]
async fn a_held_ctrl_v_that_repeats_attaches_one_image() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(500, KeyEventKind::Repeat).await;
    composer.ctrl_v(90, KeyEventKind::Repeat).await;
    composer.ctrl_v(90, KeyEventKind::Repeat).await;
    composer.ctrl_v(90, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 1);
}

#[tokio::test]
async fn two_separate_ctrl_v_gestures_attach_two_images() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(120, KeyEventKind::Release).await;
    composer.ctrl_v(400, KeyEventKind::Press).await;
    composer.ctrl_v(120, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 2);
}

#[tokio::test]
async fn a_second_ctrl_v_queued_behind_a_slow_paste_still_attaches() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(0, KeyEventKind::Release).await;
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(0, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 2);
}

#[tokio::test]
async fn lifting_ctrl_before_v_ends_the_gesture() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer
        .key(120, KeyEventKind::Release, KeyModifiers::NONE)
        .await;
    assert_eq!(composer.attached_images(), 1);

    composer.ctrl_v(400, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 2);
}

#[tokio::test]
async fn a_release_whose_press_the_terminal_kept_attaches_one_image() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer
        .key(
            0,
            KeyEventKind::Release,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )
        .await;
    assert_eq!(composer.attached_images(), 1);
}

#[tokio::test]
async fn a_kept_press_release_right_after_a_terminal_paste_adds_nothing() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.app.last_paste_instant = composer.clock.0;
    composer.ctrl_v(10, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 0);

    composer.ctrl_v(400, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 1);
}

#[tokio::test]
async fn a_terminal_without_release_events_attaches_one_image_per_separate_press() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(10, KeyEventKind::Press).await;
    assert_eq!(composer.attached_images(), 1);

    composer.ctrl_v(400, KeyEventKind::Press).await;
    assert_eq!(composer.attached_images(), 2);
}

const PASTED: &str = "PASTED";

fn text_clipboard(_paste_dir: &Path) -> ClipboardContent {
    ClipboardContent::Text(PASTED.to_string())
}

struct PromptEditor {
    app: App,
    clock: SteppedClock,
}

impl PromptEditor {
    fn with_text_on_the_clipboard(standard: bool) -> Self {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        *app.focused_pane_mut().expect("focused pane") = Pane::PromptCreator;
        app.prompt_creator_viewer = Some(crate::types::FileViewerState::new(
            std::path::PathBuf::from("/tmp/paste-prompt.md"),
            "abc".to_string(),
        ));
        app.prompt_creator_state.editing = true;
        if standard {
            crate::settings::DaemonFeatureEntry::update_from_json(
                &mut app.daemon_features,
                &serde_json::json!({ "editing_mode": "standard" }),
            );
            assert!(app.standard_editing(), "Standard editing is on");
        }
        app.clipboard_reader = text_clipboard;
        Self {
            app,
            clock: SteppedClock(Instant::now()),
        }
    }

    async fn key(&mut self, after_ms: u64, code: KeyCode, modifiers: KeyModifiers) {
        self.key_of_kind(after_ms, code, modifiers, KeyEventKind::Press)
            .await;
    }

    async fn key_of_kind(
        &mut self,
        after_ms: u64,
        code: KeyCode,
        modifiers: KeyModifiers,
        kind: KeyEventKind,
    ) {
        self.clock.0 += Duration::from_millis(after_ms);
        let key = KeyEvent::new_with_kind(code, modifiers, kind);
        step_once_with_clock(&mut self.app, key, &self.clock).await;
    }

    async fn ctrl_v(&mut self, after_ms: u64, kind: KeyEventKind) {
        self.key_of_kind(after_ms, KeyCode::Char('v'), KeyModifiers::CONTROL, kind)
            .await;
    }

    fn viewer(&self) -> &crate::types::FileViewerState {
        self.app
            .prompt_creator_viewer
            .as_ref()
            .expect("the prompt editor holds a viewer")
    }

    fn text(&self) -> String {
        self.viewer().surface.content()
    }
}

#[tokio::test]
async fn in_standard_editing_the_paste_key_pastes_the_clipboard_text_into_the_prompt_at_the_cursor_once_per_gesture()
 {
    let mut editor = PromptEditor::with_text_on_the_clipboard(true);
    editor.key(0, KeyCode::Char('x'), KeyModifiers::NONE).await;
    assert_eq!(editor.text(), "xabc", "x is typed at the cursor");
    let version = editor.viewer().content_version;

    editor.ctrl_v(0, KeyEventKind::Press).await;
    assert_eq!(
        editor.text(),
        "xPASTEDabc",
        "Ctrl-V pastes the clipboard's text at the cursor"
    );
    assert!(
        editor.app.prompt_editor_holds_unsaved_work(),
        "the prompt is unsaved"
    );
    assert_ne!(
        editor.viewer().content_version,
        version,
        "the viewer's content version moved"
    );
    assert_eq!(
        editor.app.last_paste_instant, editor.clock.0,
        "the paste key recorded its instant, so the event loop drops a bracketed paste of the same gesture"
    );

    editor.ctrl_v(120, KeyEventKind::Release).await;
    assert_eq!(
        editor.text(),
        "xPASTEDabc",
        "the release of the pasted press adds nothing"
    );

    editor.ctrl_v(400, KeyEventKind::Press).await;
    editor.ctrl_v(10, KeyEventKind::Press).await;
    assert_eq!(
        editor.text(),
        "xPASTEDPASTEDabc",
        "a second gesture pastes once more, and a press 10 ms later with no release between adds nothing"
    );
}

#[tokio::test]
async fn in_standard_editing_a_paste_key_right_after_a_terminal_paste_into_the_prompt_adds_nothing()
{
    let mut editor = PromptEditor::with_text_on_the_clipboard(true);
    editor.key(0, KeyCode::Char('x'), KeyModifiers::NONE).await;
    assert!(
        crate::prompt_creator_keys::try_paste_text_prompt_editor(&mut editor.app, PASTED),
        "the terminal's own paste lands in the prompt"
    );
    editor.app.last_paste_instant = editor.clock.0;
    assert_eq!(editor.text(), "xPASTEDabc");

    editor.ctrl_v(10, KeyEventKind::Release).await;
    assert_eq!(
        editor.text(),
        "xPASTEDabc",
        "the key of the same gesture, 10 ms later, pastes nothing"
    );

    editor.ctrl_v(400, KeyEventKind::Release).await;
    assert_eq!(
        editor.text(),
        "xPASTEDPASTEDabc",
        "a separate gesture pastes again"
    );
}

#[tokio::test]
async fn in_vim_insert_mode_the_paste_key_in_the_prompt_stays_the_engines_literal_insert() {
    let mut editor = PromptEditor::with_text_on_the_clipboard(false);
    editor.key(0, KeyCode::Char('i'), KeyModifiers::NONE).await;
    assert_eq!(
        editor.viewer().surface.mode,
        crate::types::PopupMode::Insert
    );

    editor.ctrl_v(0, KeyEventKind::Press).await;
    assert_eq!(
        editor.text(),
        "abc",
        "Ctrl-V in vim insert mode pastes nothing from the clipboard"
    );
    assert!(
        crate::vim_textarea::insert_pending(&editor.viewer().surface.vim_state),
        "the engine waits for the key to insert literally"
    );
    editor
        .key(120, KeyCode::Char('k'), KeyModifiers::NONE)
        .await;
    assert_eq!(editor.text(), "kabc", "the next key is inserted");
    assert!(
        !crate::vim_textarea::insert_pending(&editor.viewer().surface.vim_state),
        "and the literal insert is over"
    );
}

#[tokio::test]
async fn at_rest_in_vim_the_paste_key_in_the_prompt_pastes_nothing_and_is_no_command() {
    use crate::types::PopupMode;

    let mut editor = PromptEditor::with_text_on_the_clipboard(false);
    assert_eq!(editor.viewer().surface.mode, PopupMode::Normal);

    editor.ctrl_v(0, KeyEventKind::Press).await;
    assert_eq!(
        editor.text(),
        "abc",
        "Ctrl-V at rest in vim pastes nothing from the clipboard"
    );
    assert_eq!(
        editor.viewer().surface.mode,
        PopupMode::Normal,
        "the mode is still normal"
    );
    assert!(
        editor.viewer().surface.vim_state.visual.is_none(),
        "no visual mode started"
    );
    assert!(
        !crate::vim_textarea::insert_pending(&editor.viewer().surface.vim_state),
        "no literal insert waits"
    );
    assert!(
        editor.app.prompt_creator_state.editing && !editor.app.prompt_editor_holds_unsaved_work(),
        "the prompt editor is open and the prompt is not unsaved"
    );
    editor
        .key(120, KeyCode::Char('x'), KeyModifiers::NONE)
        .await;
    assert_eq!(
        editor.text(),
        "bc",
        "the next x is the delete under the cursor: the engine waited for no further key"
    );
}

#[tokio::test]
async fn in_vim_visual_mode_the_paste_key_in_the_prompt_pastes_nothing_keeps_the_selection_and_d_then_deletes_it()
 {
    use crate::types::PopupMode;
    use crate::vim_textarea::VisualMode;
    use rsi_tui_base::textarea_cursor::CursorPos;

    let mut editor = PromptEditor::with_text_on_the_clipboard(false);
    editor.key(0, KeyCode::Char('v'), KeyModifiers::NONE).await;
    editor.key(0, KeyCode::Char('l'), KeyModifiers::NONE).await;
    let selection = |editor: &PromptEditor| {
        let surface = &editor.viewer().surface;
        (
            surface.vim_state.visual,
            surface.vim_state.visual_anchor,
            surface.textarea.cursor_pos(),
            surface.mode,
        )
    };
    let before = selection(&editor);
    assert_eq!(
        before,
        (
            Some(VisualMode::Char),
            Some((0, 0)),
            (0, 1),
            PopupMode::Normal
        ),
        "v and l select the two characters ab"
    );

    editor.ctrl_v(120, KeyEventKind::Press).await;
    assert_eq!(
        editor.text(),
        "abc",
        "Ctrl-V in vim visual mode pastes nothing from the clipboard"
    );
    assert_eq!(
        selection(&editor),
        before,
        "visual mode is still on with the same anchor and cursor: Ctrl-V is not v"
    );
    assert!(
        editor.app.prompt_creator_state.editing && !editor.app.prompt_editor_holds_unsaved_work(),
        "the prompt editor is open and the prompt is not unsaved"
    );

    editor
        .key(120, KeyCode::Char('d'), KeyModifiers::NONE)
        .await;
    assert_eq!(
        editor.text(),
        "c",
        "d deletes exactly the selection that stood"
    );
    assert!(
        editor.viewer().surface.vim_state.visual.is_none(),
        "and d ends visual mode"
    );
}

#[tokio::test]
async fn in_vim_visual_mode_alt_d_in_the_prompt_deletes_nothing_keeps_the_selection_and_d_then_deletes_it()
 {
    use crate::types::PopupMode;
    use crate::vim_textarea::VisualMode;
    use rsi_tui_base::textarea_cursor::CursorPos;

    let mut editor = PromptEditor::with_text_on_the_clipboard(false);
    editor.key(0, KeyCode::Char('v'), KeyModifiers::NONE).await;
    editor.key(0, KeyCode::Char('l'), KeyModifiers::NONE).await;
    let selection = |editor: &PromptEditor| {
        let surface = &editor.viewer().surface;
        (
            surface.vim_state.visual,
            surface.vim_state.visual_anchor,
            surface.textarea.cursor_pos(),
            surface.mode,
        )
    };
    let before = selection(&editor);
    assert_eq!(
        before,
        (
            Some(VisualMode::Char),
            Some((0, 0)),
            (0, 1),
            PopupMode::Normal
        ),
        "v and l select the two characters ab"
    );

    editor.key(120, KeyCode::Char('d'), KeyModifiers::ALT).await;
    assert_eq!(
        editor.text(),
        "abc",
        "Alt-d in vim visual mode deletes nothing: it is not d"
    );
    assert_eq!(
        selection(&editor),
        before,
        "visual mode is still on with the same anchor and cursor"
    );
    assert!(
        editor.app.prompt_creator_state.editing && !editor.app.prompt_editor_holds_unsaved_work(),
        "the prompt editor is open and the prompt is not unsaved"
    );

    editor
        .key(120, KeyCode::Char('d'), KeyModifiers::NONE)
        .await;
    assert_eq!(
        editor.text(),
        "c",
        "plain d deletes exactly the selection that stood"
    );
    assert!(
        editor.viewer().surface.vim_state.visual.is_none(),
        "and d ends visual mode"
    );
}

#[tokio::test]
async fn a_terminal_paste_lands_in_the_prompt_at_the_cursor_in_vim_at_rest_in_vim_insert_mode_and_in_standard_editing()
 {
    use crate::prompt_creator_keys::try_paste_text_prompt_editor;
    use crate::types::PopupMode;

    let mut at_rest = PromptEditor::with_text_on_the_clipboard(false);
    let version = at_rest.viewer().content_version;
    assert_eq!(at_rest.viewer().surface.mode, PopupMode::Normal);
    assert!(try_paste_text_prompt_editor(&mut at_rest.app, PASTED));
    assert_eq!(
        (at_rest.text().as_str(), at_rest.viewer().surface.mode),
        ("PASTEDabc", PopupMode::Insert),
        "at rest in vim normal mode the paste enters insert mode and lands at the cursor, as in the file viewer"
    );
    assert!(at_rest.app.prompt_editor_holds_unsaved_work());
    assert_ne!(at_rest.viewer().content_version, version);

    let mut inserting = PromptEditor::with_text_on_the_clipboard(false);
    inserting
        .key(0, KeyCode::Char('A'), KeyModifiers::NONE)
        .await;
    let version = inserting.viewer().content_version;
    assert!(try_paste_text_prompt_editor(&mut inserting.app, PASTED));
    assert_eq!(
        (inserting.text().as_str(), inserting.viewer().surface.mode),
        ("abcPASTED", PopupMode::Insert),
        "in vim insert mode the paste lands at the cursor"
    );
    assert!(inserting.app.prompt_editor_holds_unsaved_work());
    assert_ne!(inserting.viewer().content_version, version);

    let mut standard = PromptEditor::with_text_on_the_clipboard(true);
    standard
        .key(0, KeyCode::Char('x'), KeyModifiers::NONE)
        .await;
    let version = standard.viewer().content_version;
    assert!(try_paste_text_prompt_editor(&mut standard.app, PASTED));
    assert_eq!(
        standard.text(),
        "xPASTEDabc",
        "in Standard editing the paste lands at the cursor"
    );
    assert!(standard.app.prompt_editor_holds_unsaved_work());
    assert_ne!(standard.viewer().content_version, version);
}

#[tokio::test]
async fn a_terminal_paste_goes_to_the_prompt_editors_open_command_line_and_not_into_the_prompt() {
    let mut editor = PromptEditor::with_text_on_the_clipboard(false);
    editor.key(0, KeyCode::Char(':'), KeyModifiers::NONE).await;
    assert!(
        editor.viewer().surface.cmdline_open(),
        "the engine's : line is open"
    );
    assert!(crate::prompt_creator_keys::try_paste_text_prompt_editor(
        &mut editor.app,
        PASTED
    ));
    assert_eq!(editor.text(), "abc", "the prompt's text is as it was");
    assert!(
        editor.viewer().surface.cmdline_open() && !editor.app.prompt_editor_holds_unsaved_work(),
        "the line is still open and the prompt is not unsaved"
    );
}

#[tokio::test]
async fn with_the_prompt_list_shown_or_another_pane_focused_a_paste_does_nothing_to_the_prompt() {
    for standard in [false, true] {
        let mut list = PromptEditor::with_text_on_the_clipboard(standard);
        list.app.prompt_creator_state.editing = false;
        list.app.prompt_creator_viewer = None;
        assert!(
            !crate::prompt_creator_keys::try_paste_text_prompt_editor(&mut list.app, PASTED),
            "standard {standard}: the prompt list takes no terminal paste"
        );
        list.ctrl_v(0, KeyEventKind::Press).await;
        assert!(
            !list.app.prompt_creator_state.editing && list.app.prompt_creator_viewer.is_none(),
            "standard {standard}: the paste key opens nothing in the prompt list"
        );

        let mut elsewhere = PromptEditor::with_text_on_the_clipboard(standard);
        *elsewhere.app.focused_pane_mut().expect("focused pane") = Pane::Settings;
        assert!(
            !crate::prompt_creator_keys::try_paste_text_prompt_editor(&mut elsewhere.app, PASTED),
            "standard {standard}: a prompt no focused pane shows takes no terminal paste"
        );
        assert!(
            !crate::prompt_creator_keys::try_paste_clipboard_prompt_editor(&mut elsewhere.app),
            "standard {standard}: nor the paste key"
        );
        assert_eq!(elsewhere.text(), "abc", "standard {standard}");
    }
}
