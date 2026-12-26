//! Standard (non-modal) editing in the inputs slice 3 left append-only
//! (#1628 slice 3b): Issues editor, create-entity topology filter and the
//! model-dropdown filter. Each test drives the production key path with the
//! operator's `editing_mode` set and asserts the positive end state.

use crate::app::App;
use crate::event::step_once;
use crate::types::{OverlayState, Pane};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn app_with(mode: &str) -> App {
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    crate::settings::DaemonFeatureEntry::update_from_json(
        &mut app.daemon_features,
        &serde_json::json!({ "editing_mode": mode }),
    );
    app
}

async fn press(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    step_once(app, KeyEvent::new(code, mods)).await;
}

async fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c), KeyModifiers::NONE).await;
    }
}

// ---- issue editor ----

fn issue_editor(title: &str) -> crate::types::IssueEditorState {
    crate::types::IssueEditorState {
        mode: crate::types::IssueEditorMode::Create,
        title: title.to_string(),
        body: String::new(),
        priority: None,
        assignee: None,
        labels: Vec::new(),
        status: None,
        dependency_issue_id: None,
        dependency_direction: rsi_common::issue_workspace::IssueDependencyDirectionV1::BlockedBy,
        dependency_candidates: Vec::new(),
        dependency_selected_row: 0,
        dependency_text: String::new(),
        filter_draft: None,
        filter_saved_view: None,
        filter_mine_assignee: None,
        base_issue: None,
        latest_issue: None,
        stale_conflict: false,
        active_field: 0,
        dirty: false,
        discard_armed: false,
        retry_key: "k".to_string(),
        error: None,
        submitted: false,
        text: Default::default(),
    }
}

fn issues_app(mode: &str) -> App {
    let mut app = app_with(mode);
    app.poll.authoritative_config_ready = true;
    let pane_id = app.active_tab().focused_pane;
    let mut state = crate::types::IssueWorkspaceState::new(Some(uuid::Uuid::new_v4()));
    state.transient.editor = Some(issue_editor("Draft"));
    *app.active_tab_mut()
        .layout
        .find_pane_mut(pane_id)
        .expect("focused pane") = Pane::Issues(state);
    app
}

fn editor_title(app: &App) -> String {
    match app.focused_pane() {
        Some(Pane::Issues(state)) => state
            .transient
            .editor
            .as_ref()
            .expect("editor open")
            .title
            .clone(),
        _ => panic!("issues pane should be focused"),
    }
}

#[tokio::test]
async fn issue_editor_title_is_edited_with_a_cursor_in_standard_mode() {
    let mut app = issues_app("standard");
    press(&mut app, KeyCode::Home, KeyModifiers::NONE).await;
    type_text(&mut app, "My ").await;
    assert_eq!(editor_title(&app), "My Draft");
    press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL).await;
    type_text(&mut app, "New").await;
    assert_eq!(editor_title(&app), "New", "select-all then type replaces");
    press(&mut app, KeyCode::Backspace, KeyModifiers::CONTROL).await;
    assert_eq!(editor_title(&app), "", "Ctrl-Backspace deletes the word");
}

#[tokio::test]
async fn issue_editor_ctrl_c_copies_a_selection_instead_of_quitting() {
    let mut app = issues_app("standard");
    press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL).await;
    press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
    assert!(!app.quit, "Ctrl-C with a selection copies");
    assert_eq!(editor_title(&app), "Draft");
}

#[tokio::test]
async fn issue_editor_edits_in_place_with_vim_keys_in_vim_mode() {
    let mut app = issues_app("vim");
    // A field opens in insert mode at the end; Left moves the cursor (#3421).
    press(&mut app, KeyCode::Left, KeyModifiers::NONE).await;
    type_text(&mut app, "!").await;
    assert_eq!(editor_title(&app), "Draf!t");
    // Esc leaves insert mode, `0x` deletes the first character in place.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    type_text(&mut app, "0x").await;
    assert_eq!(editor_title(&app), "raf!t");
}

fn pasted_text_on_the_clipboard(
    _paste_dir: &std::path::Path,
) -> crate::clipboard::ClipboardContent {
    crate::clipboard::ClipboardContent::Text("PASTED".to_string())
}

fn issue_text_surface(app: &App) -> &crate::input_surface::InputSurface {
    match app.focused_pane() {
        Some(Pane::Issues(state)) => state
            .transient
            .editor
            .as_ref()
            .and_then(|editor| editor.text.surface()),
        _ => None,
    }
    .expect("the Issue editor's text field has a surface")
}

#[tokio::test]
async fn in_vim_insert_mode_the_paste_key_in_an_issue_text_field_pastes_nothing_and_is_the_engines_literal_insert()
 {
    let mut app = issues_app("vim");
    app.clipboard_reader = pasted_text_on_the_clipboard;
    press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL).await;
    assert_eq!(
        editor_title(&app),
        "Draft",
        "Ctrl-V in vim insert mode pastes nothing from the clipboard"
    );
    assert!(
        crate::vim_textarea::insert_pending(&issue_text_surface(&app).vim_state),
        "the engine waits for the key to insert literally"
    );
    type_text(&mut app, "k").await;
    assert_eq!(editor_title(&app), "Draftk", "the next key is inserted");
    assert!(
        !crate::vim_textarea::insert_pending(&issue_text_surface(&app).vim_state),
        "and the literal insert is over"
    );
}

#[tokio::test]
async fn at_rest_in_vim_the_paste_key_in_an_issue_text_field_pastes_nothing_and_is_no_command() {
    let mut app = issues_app("vim");
    app.clipboard_reader = pasted_text_on_the_clipboard;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    assert_eq!(
        issue_text_surface(&app).mode,
        crate::types::PopupMode::Normal,
        "Esc leaves insert mode"
    );
    press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL).await;
    assert_eq!(
        editor_title(&app),
        "Draft",
        "Ctrl-V at rest in vim pastes nothing from the clipboard"
    );
    let surface = issue_text_surface(&app);
    assert_eq!(
        surface.mode,
        crate::types::PopupMode::Normal,
        "the mode is still normal"
    );
    assert!(surface.vim_state.visual.is_none(), "no visual mode started");
    type_text(&mut app, "x").await;
    assert_eq!(
        editor_title(&app),
        "Draf",
        "the next x is the delete under the cursor: the engine waited for no further key"
    );
}

#[tokio::test]
async fn in_vim_visual_mode_the_paste_key_in_an_issue_text_field_pastes_nothing_keeps_the_selection_and_d_then_deletes_it()
 {
    use crate::types::PopupMode;
    use crate::vim_textarea::VisualMode;
    use rsi_tui_base::textarea_cursor::CursorPos;

    let mut app = issues_app("vim");
    app.clipboard_reader = pasted_text_on_the_clipboard;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    type_text(&mut app, "vh").await;
    let selection = |app: &App| {
        let surface = issue_text_surface(app);
        (
            surface.vim_state.visual,
            surface.vim_state.visual_anchor,
            surface.textarea.cursor_pos(),
            surface.mode,
        )
    };
    let before = selection(&app);
    assert_eq!(
        before,
        (
            Some(VisualMode::Char),
            Some((0, 4)),
            (0, 3),
            PopupMode::Normal
        ),
        "v and h select the two characters ft"
    );

    press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL).await;
    assert_eq!(
        editor_title(&app),
        "Draft",
        "Ctrl-V in vim visual mode pastes nothing from the clipboard"
    );
    assert_eq!(
        selection(&app),
        before,
        "visual mode is still on with the same anchor and cursor: Ctrl-V is not v"
    );

    type_text(&mut app, "d").await;
    assert_eq!(
        editor_title(&app),
        "Dra",
        "d deletes exactly the selection that stood"
    );
    assert!(
        issue_text_surface(&app).vim_state.visual.is_none(),
        "and d ends visual mode"
    );
}

#[tokio::test]
async fn in_standard_editing_the_paste_key_in_an_issue_text_field_pastes_nothing() {
    let mut app = issues_app("standard");
    app.clipboard_reader = pasted_text_on_the_clipboard;
    press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL).await;
    assert_eq!(
        editor_title(&app),
        "Draft",
        "Ctrl-V in Standard editing pastes nothing from the clipboard"
    );
    type_text(&mut app, "x").await;
    assert_eq!(
        editor_title(&app),
        "Draftx",
        "the next character is typed at the cursor"
    );
}

// ---- model-dropdown filter ----

#[test]
fn model_dropdown_filter_edits_in_place_in_standard_mode_only() {
    use crate::widget::model_dropdown::{ModelDropdownAction, handle_model_dropdown_key};
    let models = vec![
        ("alpha-1".to_string(), "alpha-1".to_string()),
        ("beta-2".to_string(), "beta-2".to_string()),
    ];
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut state = crate::types::ModelDropdownState::new(
        rsi_common::types::SessionProvider::Claude,
        models.clone(),
        None,
    );
    let typed = |state: &mut crate::types::ModelDropdownState, text: &str, standard| {
        for c in text.chars() {
            handle_model_dropdown_key(state, &key(KeyCode::Char(c)), &[], standard);
        }
    };
    typed(&mut state, "/", true);
    assert!(state.filter_editing);
    typed(&mut state, "bta", true);
    handle_model_dropdown_key(&mut state, &key(KeyCode::Left), &[], true);
    handle_model_dropdown_key(&mut state, &key(KeyCode::Left), &[], true);
    typed(&mut state, "e", true);
    assert_eq!(state.filter_query, "beta");
    assert_eq!(
        handle_model_dropdown_key(&mut state, &key(KeyCode::Home), &[], true),
        ModelDropdownAction::Consumed
    );
    typed(&mut state, "x", true);
    assert_eq!(state.filter_query, "xbeta");

    // Vim mode keeps the append-only query.
    let mut vim = crate::types::ModelDropdownState::new(
        rsi_common::types::SessionProvider::Claude,
        models,
        None,
    );
    typed(&mut vim, "/", false);
    typed(&mut vim, "ab", false);
    handle_model_dropdown_key(&mut vim, &key(KeyCode::Left), &[], false);
    typed(&mut vim, "c", false);
    assert_eq!(vim.filter_query, "abc");
}

// ---- file viewer selection highlight ----

#[tokio::test]
async fn file_viewer_highlights_its_selection_in_standard_mode() {
    let _theme = crate::ui::theme::pin_theme_state();
    use ratatui::{Terminal, backend::TestBackend};
    let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
    *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
    crate::settings::DaemonFeatureEntry::update_from_json(
        &mut app.daemon_features,
        &serde_json::json!({ "editing_mode": "standard" }),
    );
    app.sessions.get_mut(&id).unwrap().file_viewer = Some(crate::types::FileViewerState::new(
        std::path::PathBuf::from("/tmp/standard-viewer.txt"),
        "selected words".to_string(),
    ));
    let draw = |app: &mut App| {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .filter(|c| c.bg == crate::ui::theme::visual_selection_bg())
            .count()
    };
    assert_eq!(
        draw(&mut app),
        0,
        "nothing is highlighted without a selection"
    );
    press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL).await;
    assert!(
        draw(&mut app) >= "selected words".len(),
        "select-all highlights the text"
    );
}

// ---- create-entity topology filter ----

async fn topology_app(mode: &str) -> App {
    let mut app = app_with(mode);
    crate::overlay::create_entity_form::open_create_entity_form(
        &mut app,
        rsi_common::types::SessionKind::Epic,
        None,
    )
    .await;
    let topology = |name: &str| rsi_common::types::Topology {
        id: uuid::Uuid::new_v4(),
        name: name.to_string(),
        definition: rsi_common::types::TopologyDefinition {
            nodes: Vec::new(),
            edges: Vec::new(),
            until: None,
        },
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    if let OverlayState::CreateEntityForm {
        focused_field,
        topology_choices,
        ..
    } = &mut app.overlay
    {
        *focused_field = crate::types::CreateEntityField::Topology;
        *topology_choices = vec![topology("alpha"), topology("alpine"), topology("beta")];
    } else {
        panic!("the create form should be open");
    }
    app
}

fn topology_filter(app: &App) -> String {
    match &app.overlay {
        OverlayState::CreateEntityForm {
            topology_filter, ..
        } => topology_filter.clone(),
        _ => panic!("the create form should be open"),
    }
}

#[tokio::test]
async fn topology_filter_is_edited_in_place_and_every_printable_key_types() {
    let mut app = topology_app("standard").await;
    // `j`, `k` and `G` are list keys in Vim but ordinary letters here.
    type_text(&mut app, "jkalp").await;
    assert_eq!(topology_filter(&app), "jkalp");
    press(&mut app, KeyCode::Home, KeyModifiers::NONE).await;
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE).await;
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE).await;
    assert_eq!(topology_filter(&app), "alp");
    press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL).await;
    type_text(&mut app, "be").await;
    assert_eq!(topology_filter(&app), "be");
    press(&mut app, KeyCode::Down, KeyModifiers::NONE).await;
    assert_eq!(topology_filter(&app), "be", "Down navigates the list");
}

#[tokio::test]
async fn topology_filter_keeps_vim_list_keys_in_vim_mode() {
    let mut app = topology_app("vim").await;
    type_text(&mut app, "al").await;
    press(&mut app, KeyCode::Left, KeyModifiers::NONE).await;
    type_text(&mut app, "p").await;
    assert_eq!(topology_filter(&app), "alp", "Vim mode appends, as before");
}
