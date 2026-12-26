//! A test for every row of the vim conflict table (#6585 S13).
//!
//! `VIM_CONFLICTS` lists each vim key an RSI binding pre-empts and the
//! surfaces where it does. Each surface has one test here that drives the
//! surface's real key path (`event::step_once`, or the surface's own handler
//! where it has none) for every row naming the surface, and asserts the two
//! halves of the claim:
//!
//! - the vim key does not run the vim feature there: the text, the cursor and
//!   the engine's state stay as they were, and
//! - the RSI binding wins: the keymap resolves the key to the documented RSI
//!   action, or its effect shows (a notification, an overlay, a flag).
//!
//! `Rows::done` fails when a row naming the surface has no probe, so a row
//! added to `conflicts.rs` cannot ship without its test. The engine half of
//! the cap-bound rows (the key does its job where no row pre-empts it) is in
//! `rsi-tui-base`'s `vim_textarea::conflicts_tests`.

use crate::app::App;
use crate::event::step_once;
use crate::input_surface::InputSurface;
use crate::modalkit_types::InsertStyle;
use crate::types::{OverlayState, Pane, PopupMode};
use crate::vim_textarea::{VIM_CONFLICTS, VimSurface};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_tui_base::textarea_cursor::CursorPos;
use uuid::Uuid;

const HINT: &str = "Ctrl-C does not quit seed. Press Esc, then :q (or ZZ) to quit";

// ---- bookkeeping ----

/// The probes of one surface: which rows were checked and what failed.
struct Rows {
    surface: VimSurface,
    seen: Vec<&'static str>,
    failures: Vec<String>,
}

impl Rows {
    fn new(surface: VimSurface) -> Self {
        Self {
            surface,
            seen: Vec::new(),
            failures: Vec::new(),
        }
    }

    /// Record one assertion of row `key` (the key exactly as `conflicts.rs`
    /// writes it); the row must exist and name this surface.
    fn check(&mut self, key: &'static str, holds: bool, what: &str) {
        let row = VIM_CONFLICTS
            .iter()
            .find(|row| row.key == key)
            .unwrap_or_else(|| panic!("no conflict row {key:?}"));
        assert!(
            row.applies_to(self.surface),
            "row {key:?} does not name {:?}",
            self.surface
        );
        if !self.seen.contains(&key) {
            self.seen.push(key);
        }
        if !holds {
            self.failures
                .push(format!("{key} on {:?}: {what}", self.surface));
        }
    }

    /// Every row naming the surface was probed, and every assertion held.
    fn done(self) {
        let missing: Vec<&str> = VIM_CONFLICTS
            .iter()
            .filter(|row| row.applies_to(self.surface))
            .map(|row| row.key)
            .filter(|key| !self.seen.contains(key))
            .collect();
        assert!(
            missing.is_empty(),
            "{:?}: conflict rows without a probe: {missing:?}",
            self.surface
        );
        assert!(self.failures.is_empty(), "{:#?}", self.failures);
    }
}

pub(crate) fn parse(keys: &str) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let mut rest = keys;
    while let Some(ch) = rest.chars().next() {
        if ch == '<'
            && let Some(end) = rest.find('>')
        {
            let name = &rest[1..end];
            let key = match name {
                "CR" => Some(KeyEvent::from(KeyCode::Enter)),
                "Esc" => Some(KeyEvent::from(KeyCode::Esc)),
                "BS" => Some(KeyEvent::from(KeyCode::Backspace)),
                "Up" => Some(KeyEvent::from(KeyCode::Up)),
                "Down" => Some(KeyEvent::from(KeyCode::Down)),
                "Tab" => Some(KeyEvent::from(KeyCode::Tab)),
                _ => name
                    .strip_prefix("C-")
                    .and_then(|c| c.chars().next())
                    .map(|c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)),
            };
            if let Some(key) = key {
                out.push(key);
                rest = &rest[end + 1..];
                continue;
            }
        }
        out.push(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        rest = &rest[ch.len_utf8()..];
    }
    out
}

pub(crate) async fn press(app: &mut App, keys: &str) {
    for key in parse(keys) {
        step_once(app, key).await;
    }
}

/// What the RSI keymap resolves `keys` to, without the history checkpoints
/// and no-ops the keymap adds around every command.
fn keymap(keys: &str) -> Vec<String> {
    use keybindings::BindingMachine;
    use modalkit::key::TerminalKey;
    let mut km = crate::keybindings::build_key_manager();
    for key in parse(keys) {
        km.input_key(TerminalKey::from(key));
    }
    let mut out = Vec::new();
    while let Some((action, _)) = km.pop() {
        let text = format!("{action:?}");
        if text != "NoOp" && text != "Editor(History(Checkpoint))" {
            out.push(text);
        }
    }
    out
}

fn resolves_to(keys: &str, action: &str) -> bool {
    keymap(keys).first().is_some_and(|a| a.starts_with(action))
}

fn notified(app: &App, text: &str) -> bool {
    app.notifications.iter().any(|n| n.message.contains(text))
}

/// The engine left the surface as it was: same text, same cursor, no engine
/// mode, command line or pending command started.
fn untouched(surface: &InputSurface, text: &str, cursor: (usize, usize)) -> bool {
    let state = &surface.vim_state;
    surface.content() == text
        && surface.textarea.cursor_pos() == cursor
        && state.cmdline.is_none()
        && state.pending_operator.is_none()
        && !state.pending_replace
        && !state.pending_register_prefix
        && state.insert.is_none()
        && state.macros.recording().is_none()
}

fn ctrl_event(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

/// `CTRL-V` is bound in the paste table, which is checked before every handler
/// (`event::step_once`). The owner of the input bar, of an overlay, of the
/// file viewer and, in Standard editing, of the prompt editor pastes the
/// clipboard there. In the prompt editor in vim mode and in an Issue's text
/// field no owner takes the paste key, and it goes on to the surface (#1380).
/// A real paste reads the host clipboard, so the probe asserts the binding,
/// not a paste.
fn ctrl_v_is_the_paste(rows: &mut Rows) {
    use crate::key_tables::{PASTE_KEYS, PasteEffect, PasteGuard};
    let entry = crate::key_tables::lookup(PASTE_KEYS, ctrl_event('v'), |g| {
        matches!(g, PasteGuard::PressOrRelease)
    });
    rows.check(
        "CTRL-V",
        entry.map(|e| e.effect) == Some(PasteEffect::PasteClipboard),
        "the paste table binds Ctrl-V",
    );
}

/// `CTRL-C` shows the exit hint and never quits, in visual and insert mode.
fn ctrl_c_shows_the_hint(rows: &mut Rows, app: &App, key: &'static str, still_open: bool) {
    rows.check(key, notified(app, HINT), "the exit hint is shown");
    rows.check(key, !app.quit, "Ctrl-C must not quit");
    rows.check(key, still_open, "the surface stays as it was");
}

// ---- the session input bar ----

fn bar(draft: &str, cursor: (usize, usize)) -> (Box<App>, Uuid) {
    let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
    *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
    app.prompt_processor = None;
    if !draft.is_empty() {
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str(draft);
        surface.mode = PopupMode::Normal;
        surface
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Jump(
                cursor.0 as u16,
                cursor.1 as u16,
            ));
    }
    (Box::new(app), id)
}

fn bar_surface(app: &App, id: Uuid) -> &InputSurface {
    &app.sessions[&id].input_bar.surface
}

#[tokio::test]
async fn input_bar_rsi_bindings_win() {
    use crate::key_tables::{
        DETAIL_SCROLL_KEYS, DetailScrollEffect, GLOBAL_KEY_INTERCEPTS, GlobalEffect,
    };
    let mut r = Rows::new(VimSurface::SessionInputBar);

    // X: INTERRUPT NOW.
    let (mut app, id) = bar("abcdef", (0, 3));
    press(&mut app, "X").await;
    r.check(
        "X",
        untouched(bar_surface(&app, id), "abcdef", (0, 3)),
        "the draft is not edited",
    );
    r.check(
        "X",
        resolves_to("X", "Application(HardInterruptSession)"),
        "X is the hard interrupt",
    );
    r.check("X", !app.notifications.is_empty(), "the interrupt ran");

    // p / P / " with an empty draft belong to the session view.
    let (mut app, id) = bar("", (0, 0));
    press(&mut app, "p").await;
    r.check(
        "p / P / \"{reg} (empty draft)",
        resolves_to("p", "Application(TogglePromptPreview)")
            && !matches!(app.overlay, OverlayState::None),
        "p opens the prompt preview",
    );
    let (mut app, id2) = bar("", (0, 0));
    press(&mut app, "P").await;
    r.check(
        "p / P / \"{reg} (empty draft)",
        resolves_to("P", "Application(TogglePinSession)") && !app.notifications.is_empty(),
        "P pins the session",
    );
    press(&mut app, "\"").await;
    r.check(
        "p / P / \"{reg} (empty draft)",
        untouched(bar_surface(&app, id2), "", (0, 0)),
        "\" names no register on an empty draft",
    );
    let _ = id;

    // U and the g prefix on an empty draft.
    let (mut app, id) = bar("", (0, 0));
    press(&mut app, "U").await;
    r.check(
        "U / g- / g+ (empty draft)",
        resolves_to("U", "Application(UnarchiveSession)") && !app.notifications.is_empty(),
        "U unarchives the session",
    );
    press(&mut app, "g").await;
    r.check(
        "U / g- / g+ (empty draft)",
        app.vim_machine_prefix == Some('g') && !bar_surface(&app, id).vim_state.pending_g,
        "g is the global prefix, not the engine's",
    );

    // ]p / [p: the attention prefixes.
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "]p").await;
    r.check(
        "]p / [p",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && resolves_to("]a", "Application(NextAttention)")
            && resolves_to("[a", "Application(PrevAttention)"),
        "] and [ lead the attention jumps; no indented put",
    );

    // CTRL-A: the AI command.
    let (mut app, id) = bar("x 9", (0, 0));
    press(&mut app, "<C-a>").await;
    r.check(
        "CTRL-A",
        untouched(bar_surface(&app, id), "x 9", (0, 0)) && notified(&app, "AI assistant requires"),
        "Ctrl-A opens the AI command, the number stays",
    );

    // CTRL-O / CTRL-I / <Tab>: the session jumplist.
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "<C-o><C-i><Tab>").await;
    let back = crate::key_tables::lookup(GLOBAL_KEY_INTERCEPTS, ctrl_event('o'), |_| true);
    let forward = crate::key_tables::lookup(GLOBAL_KEY_INTERCEPTS, ctrl_event('i'), |_| true);
    r.check(
        "CTRL-O / CTRL-I / <Tab>",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && back.map(|e| e.effect) == Some(GlobalEffect::JumpBack)
            && forward.map(|e| e.effect) == Some(GlobalEffect::JumpForward),
        "Ctrl-O and Ctrl-I are the session jumplist",
    );

    // CTRL-G: the input modal.
    let (mut app, id) = bar("abc", (0, 0));
    press(&mut app, "<C-g>").await;
    r.check(
        "CTRL-G",
        matches!(&app.overlay, OverlayState::InputModal { surface, .. } if surface.content() == "abc")
            && bar_surface(&app, id).content().is_empty(),
        "Ctrl-G opens the input modal with the draft",
    );

    // CTRL-Y: compile the prompt.
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "<C-y>").await;
    r.check(
        "CTRL-Y",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && notified(&app, "No prompt processor configured"),
        "Ctrl-Y compiles the prompt",
    );

    // CTRL-D / CTRL-U / CTRL-F / CTRL-B: transcript scroll.
    let (mut app, id) = bar("a\nb\nc\nd", (0, 0));
    press(&mut app, "<C-d><C-u><C-f><C-b>").await;
    r.check(
        "CTRL-D / CTRL-U / CTRL-F / CTRL-B",
        untouched(bar_surface(&app, id), "a\nb\nc\nd", (0, 0))
            && resolves_to("<C-d>", "Scroll(Direction2D(Down, HalfPage")
            && resolves_to("<C-u>", "Scroll(Direction2D(Up, HalfPage")
            && resolves_to("<C-f>", "Scroll(Direction2D(Down, Page")
            && resolves_to("<C-b>", "Scroll(Direction2D(Up, Page"),
        "the keys scroll the transcript; the cursor stays",
    );

    // CTRL-W: pane focus.
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "<C-w>h").await;
    r.check(
        "CTRL-W",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && resolves_to("<C-w>h", "Window(Focus(Direction2D(Left"),
        "Ctrl-W h moves the pane focus",
    );

    // ZZ / ZQ quit rsi.
    for keys in ["ZZ", "ZQ"] {
        let (mut app, _) = bar("abc", (0, 0));
        press(&mut app, keys).await;
        r.check(
            "ZZ / ZQ",
            app.quit && resolves_to(keys, "Application(Quit)"),
            "ZZ and ZQ quit rsi",
        );
    }

    // / filters sessions; ? is contextual help; n / N step the filter.
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "/").await;
    r.check(
        "/",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && resolves_to("/", "Application(EnterSearch)"),
        "/ is the session filter",
    );
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "?").await;
    r.check(
        "?",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && resolves_to("?", "Application(ToggleKeybindingsHelp)")
            && !matches!(app.overlay, OverlayState::None),
        "? opens contextual help",
    );
    let (mut app, id) = bar("foo bar foo", (0, 0));
    press(&mut app, "*n").await;
    r.check(
        "n / N",
        bar_surface(&app, id).textarea.cursor_pos() == (0, 8)
            && resolves_to("n", "Application(NextSearchMatch)")
            && resolves_to("N", "Application(PrevSearchMatch)"),
        "n steps the session filter; the engine's search does not repeat",
    );
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, ":").await;
    r.check(
        ":",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && !matches!(app.overlay, OverlayState::None),
        ": opens the RSI command line",
    );
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "><").await;
    r.check(
        "> / <",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && resolves_to(">", "Application(NextTab)")
            && resolves_to("<", "Application(PrevTab)"),
        "> and < switch tabs, no shift operator",
    );
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "HL").await;
    r.check(
        "H / L",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && resolves_to("H", "Application(AscendContainer)")
            && resolves_to("L", "Application(EnterSession)")
            && !app.notifications.is_empty(),
        "H ascends, L opens",
    );
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "-<CR>").await;
    r.check(
        "- / <CR> / <BS>",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && resolves_to("-", "Application(AscendContainer)")
            && resolves_to("<CR>", "Application(EnterSession)")
            && resolves_to("<BS>", "Application(AscendOrBack)"),
        "- ascends, Enter opens, Backspace goes back",
    );

    // Marks and macros on an empty draft.
    let (mut app, id) = bar("", (0, 0));
    press(&mut app, "qa").await;
    r.check(
        "m{a-z} / '{mark} / `{mark} / q / @ (empty draft)",
        untouched(bar_surface(&app, id), "", (0, 0)),
        "q records nothing on an empty draft",
    );
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "zt").await;
    r.check(
        "zt / zz / zb / zo / zc / za / zM / zR / zs",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && resolves_to("zt", "Application(ToggleThinkingEvents)")
            && resolves_to("zo", "Application(OpenFold)")
            && resolves_to("zc", "Application(CloseFold)")
            && resolves_to("za", "Application(ToggleFold)")
            && resolves_to("zM", "Application(CloseAllFolds)")
            && resolves_to("zR", "Application(OpenAllFolds)")
            && resolves_to("zs", "Application(ToggleSystemEvents)")
            && resolves_to("zz", "Scroll(CursorPos(Middle")
            && resolves_to("zb", "Scroll(CursorPos(End"),
        "the z prefix is the transcript's folds and toggles",
    );

    // Space is the leader.
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, " ").await;
    r.check(
        "<Space>",
        untouched(bar_surface(&app, id), "abc", (0, 1)) && app.vim_machine_prefix == Some(' '),
        "Space starts the leader sequence; the cursor does not move",
    );

    // Up / Down scroll the transcript.
    let (mut app, id) = bar("a\nb", (0, 0));
    press(&mut app, "<Down><Up>").await;
    let scrolls = [
        (KeyCode::Up, DetailScrollEffect::ScrollUp),
        (KeyCode::Down, DetailScrollEffect::ScrollDown),
    ]
    .into_iter()
    .all(|(code, effect)| {
        crate::key_tables::lookup(DETAIL_SCROLL_KEYS, KeyEvent::from(code), |_| true)
            .map(|e| e.effect)
            == Some(effect)
    });
    r.check(
        "<Up> / <Down>",
        untouched(bar_surface(&app, id), "a\nb", (0, 0)) && scrolls,
        "Up and Down scroll the transcript; the cursor does not move",
    );

    // R rotates the session's context.
    let (mut app, id) = bar("abc", (0, 1));
    press(&mut app, "R").await;
    r.check(
        "R",
        untouched(bar_surface(&app, id), "abc", (0, 1))
            && bar_surface(&app, id).mode == PopupMode::Normal
            && resolves_to("R", "Application(RotateSession)")
            && !app.notifications.is_empty(),
        "R rotates the session; no Replace mode",
    );

    // Insert-mode CTRL-A / CTRL-Y keep the AI and compile chords.
    let (mut app, id) = bar("x 9", (0, 0));
    crate::input_bar::enter_insert_mode(&mut app, id, InsertStyle::Insert);
    press(&mut app, "<C-a>").await;
    r.check(
        "CTRL-A (insert mode)",
        bar_surface(&app, id).content() == "x 9"
            && bar_surface(&app, id).mode == PopupMode::Insert
            && notified(&app, "AI assistant requires"),
        "insert-mode Ctrl-A opens the AI command, not the last insert",
    );
    let (mut app, id) = bar("x 9", (0, 0));
    crate::input_bar::enter_insert_mode(&mut app, id, InsertStyle::Insert);
    press(&mut app, "<C-y>").await;
    r.check(
        "CTRL-Y (insert mode)",
        bar_surface(&app, id).content() == "x 9"
            && bar_surface(&app, id).mode == PopupMode::Insert
            && notified(&app, "No prompt processor configured"),
        "insert-mode Ctrl-Y compiles, not the character above",
    );

    // CTRL-C in visual and insert mode.
    let (mut app, id) = bar("abc", (0, 0));
    press(&mut app, "v<C-c>").await;
    let open = bar_surface(&app, id).vim_state.visual.is_some();
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (visual mode)", open);
    let (mut app, id) = bar("abc", (0, 0));
    crate::input_bar::enter_insert_mode(&mut app, id, InsertStyle::Insert);
    press(&mut app, "<C-c>").await;
    let open =
        bar_surface(&app, id).mode == PopupMode::Insert && bar_surface(&app, id).content() == "abc";
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (insert mode)", open);

    ctrl_v_is_the_paste(&mut r);
    r.done();
}

// ---- the prompt overlays ----

fn prompt_app() -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.prompt_processor = None;
    app.selected_provider = rsi_common::types::SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5".to_string());
    app.selected_effort = None;
    crate::overlay::open_blank_popup(&mut app);
    app
}

fn prompt_surface(app: &App) -> &InputSurface {
    match app.focused_input_overlay() {
        Some(OverlayState::Prompt { surface, .. }) => surface,
        _ => panic!("expected a prompt overlay"),
    }
}

fn prompt_settings_side(app: &App) -> bool {
    match app.focused_input_overlay() {
        Some(OverlayState::Prompt { launch, .. }) => launch.open,
        _ => false,
    }
}

#[tokio::test]
async fn prompt_overlay_rsi_bindings_win() {
    let mut r = Rows::new(VimSurface::PromptOverlay);

    // ? is contextual help.
    let mut app = prompt_app();
    press(&mut app, "abc<Esc>?").await;
    r.check(
        "?",
        untouched(prompt_surface(&app), "abc", (0, 2))
            && !matches!(app.overlay, OverlayState::None),
        "? opens contextual help; no backward search",
    );

    // CTRL-E cycles the reasoning effort, in normal and insert mode.
    let mut app = prompt_app();
    press(&mut app, "abc<Esc><C-e>").await;
    r.check(
        "CTRL-E",
        untouched(prompt_surface(&app), "abc", (0, 2)) && app.selected_effort.is_some(),
        "Ctrl-E cycles the effort",
    );
    let mut app = prompt_app();
    press(&mut app, "abc<C-e>").await;
    r.check(
        "CTRL-E (insert mode)",
        prompt_surface(&app).content() == "abc"
            && prompt_surface(&app).mode == PopupMode::Insert
            && app.selected_effort.is_some(),
        "insert-mode Ctrl-E cycles the effort, not the character below",
    );

    // CTRL-Q closes the prompt; it is neither literal insert nor a block.
    let mut app = prompt_app();
    press(&mut app, "abc<C-q>").await;
    r.check(
        "CTRL-Q (insert mode)",
        app.input_overlays.is_empty(),
        "insert-mode Ctrl-Q closes the prompt",
    );
    let mut app = prompt_app();
    press(&mut app, "abc<Esc><C-q>").await;
    let normal_closes = app.input_overlays.is_empty();
    let mut app = prompt_app();
    press(&mut app, "abc<Esc>v<C-q>").await;
    r.check(
        "CTRL-Q (normal and visual mode)",
        normal_closes && app.input_overlays.is_empty(),
        "Ctrl-Q closes the prompt in normal and visual mode, no block",
    );

    // CTRL-A and CTRL-Y keep the AI and compile chords in insert mode.
    let mut app = prompt_app();
    press(&mut app, "x 9<C-a>").await;
    r.check(
        "CTRL-A (insert mode)",
        prompt_surface(&app).content() == "x 9" && notified(&app, "AI assistant requires"),
        "insert-mode Ctrl-A opens the AI command",
    );
    let mut app = prompt_app();
    press(&mut app, "x 9<C-y>").await;
    r.check(
        "CTRL-Y (insert mode)",
        prompt_surface(&app).content() == "x 9" && notified(&app, "prompt processor"),
        "insert-mode Ctrl-Y compiles the prompt",
    );

    // CTRL-T launches in a new tab.
    let mut app = prompt_app();
    press(&mut app, "abc<C-t>").await;
    r.check(
        "CTRL-T (insert mode)",
        (app.input_overlays.is_empty() || prompt_surface(&app).content() == "abc")
            && (app.input_overlays.is_empty() || !app.notifications.is_empty()),
        "insert-mode Ctrl-T launches in a new tab, no indent",
    );

    // CTRL-O flips the prompt to its settings side.
    let mut app = prompt_app();
    press(&mut app, "abc<C-o>").await;
    r.check(
        "CTRL-O (insert mode)",
        prompt_settings_side(&app)
            && prompt_surface(&app).content() == "abc"
            && prompt_surface(&app).vim_state.ctrl_o.is_none(),
        "Ctrl-O flips the prompt; no one-shot normal command",
    );

    // CTRL-J focuses the next stacked prompt; CTRL-M opens the model dropdown.
    let mut app = prompt_app();
    crate::overlay::open_blank_popup(&mut app);
    app.focused_input_idx = 0;
    press(&mut app, "ab<C-j>").await;
    let moved = app.focused_input_idx == 1;
    app.focused_input_idx = 0;
    press(&mut app, "<C-m>").await;
    let dropdown = matches!(
        app.focused_input_overlay(),
        Some(OverlayState::Prompt { model_dropdown, .. }) if model_dropdown.open
    );
    r.check(
        "CTRL-J / CTRL-M (insert mode)",
        moved && dropdown && prompt_surface(&app).content() == "ab",
        "Ctrl-J focuses the next prompt, Ctrl-M opens the model dropdown; no line break",
    );

    // CTRL-C: the exit hint.
    let mut app = prompt_app();
    press(&mut app, "abc<Esc>v<C-c>").await;
    let open = prompt_surface(&app).vim_state.visual.is_some();
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (visual mode)", open);
    let mut app = prompt_app();
    press(&mut app, "abc<C-c>").await;
    let open =
        prompt_surface(&app).mode == PopupMode::Insert && prompt_surface(&app).content() == "abc";
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (insert mode)", open);

    ctrl_v_is_the_paste(&mut r);
    r.done();
}

// ---- the input modal ----

fn modal_app() -> Box<App> {
    let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
    *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
    app.prompt_processor = None;
    app.overlay = OverlayState::InputModal {
        overlay_id: Uuid::new_v4(),
        surface: InputSurface::new_insert(),
        session_id: id,
    };
    Box::new(app)
}

fn modal_surface(app: &App) -> Option<&InputSurface> {
    match &app.overlay {
        OverlayState::InputModal { surface, .. } => Some(surface),
        _ => None,
    }
}

#[tokio::test]
async fn input_modal_rsi_bindings_win() {
    let mut r = Rows::new(VimSurface::InputModal);

    let mut app = modal_app();
    press(&mut app, "abc<C-q>").await;
    r.check(
        "CTRL-Q (insert mode)",
        modal_surface(&app).is_none(),
        "insert-mode Ctrl-Q closes the modal",
    );
    let mut app = modal_app();
    press(&mut app, "abc<Esc><C-q>").await;
    let normal_closes = modal_surface(&app).is_none();
    let mut app = modal_app();
    press(&mut app, "abc<Esc>v<C-q>").await;
    r.check(
        "CTRL-Q (normal and visual mode)",
        normal_closes && modal_surface(&app).is_none(),
        "Ctrl-Q closes the modal in normal and visual mode, no block",
    );

    let mut app = modal_app();
    press(&mut app, "x 9<C-a>").await;
    r.check(
        "CTRL-A (insert mode)",
        modal_surface(&app).is_some_and(|s| s.content() == "x 9")
            && notified(&app, "AI assistant requires"),
        "insert-mode Ctrl-A opens the AI command",
    );
    let mut app = modal_app();
    press(&mut app, "x 9<C-y>").await;
    r.check(
        "CTRL-Y (insert mode)",
        modal_surface(&app).is_some_and(|s| s.content() == "x 9")
            && notified(&app, "No prompt processor configured"),
        "insert-mode Ctrl-Y compiles the prompt",
    );

    let mut app = modal_app();
    press(&mut app, "abc<Esc>v<C-c>").await;
    let open = modal_surface(&app).is_some_and(|s| s.vim_state.visual.is_some());
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (visual mode)", open);
    let mut app = modal_app();
    press(&mut app, "abc<C-c>").await;
    let open =
        modal_surface(&app).is_some_and(|s| s.mode == PopupMode::Insert && s.content() == "abc");
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (insert mode)", open);

    ctrl_v_is_the_paste(&mut r);
    r.done();
}

// ---- the file viewer ----

fn viewer_app(text: &str) -> (Box<App>, Uuid) {
    let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
    *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
    let mut viewer = crate::types::FileViewerState::new(
        std::path::PathBuf::from("/tmp/vim-conflict-viewer.txt"),
        text.to_string(),
    );
    viewer.viewport_height = 10;
    app.sessions.get_mut(&id).unwrap().file_viewer = Some(viewer);
    (Box::new(app), id)
}

fn viewer_of(app: &App, id: Uuid) -> Option<&crate::types::FileViewerState> {
    app.sessions.get(&id).and_then(|s| s.file_viewer.as_ref())
}

#[tokio::test]
async fn file_viewer_rsi_bindings_win() {
    use crate::key_tables::{GLOBAL_KEY_INTERCEPTS, GlobalEffect};
    let mut r = Rows::new(VimSurface::FileViewer);

    // The scroll keys scroll the viewer.
    let lines: Vec<String> = (0..60).map(|n| format!("line {n}")).collect();
    let text = lines.join("\n");
    for keys in ["<C-d>", "<C-f>"] {
        let (mut app, id) = viewer_app(&text);
        press(&mut app, keys).await;
        let v = viewer_of(&app, id).unwrap();
        r.check(
            "CTRL-D / CTRL-U / CTRL-F / CTRL-B",
            v.viewport_top > 0 && v.surface.content() == text,
            "the key scrolls the viewer",
        );
    }
    for keys in ["<C-u>", "<C-b>"] {
        let (mut app, id) = viewer_app(&text);
        press(&mut app, "<C-f><C-f>").await;
        let before = viewer_of(&app, id).unwrap().viewport_top;
        press(&mut app, keys).await;
        let v = viewer_of(&app, id).unwrap();
        r.check(
            "CTRL-D / CTRL-U / CTRL-F / CTRL-B",
            v.viewport_top < before && v.surface.content() == text,
            "the key scrolls the viewer back",
        );
    }

    // q closes the viewer; no macro recording.
    let (mut app, id) = viewer_app("abc");
    press(&mut app, "qa").await;
    r.check(
        "q",
        viewer_of(&app, id).is_none(),
        "q closes the file viewer",
    );

    // Space is the leader.
    let (mut app, id) = viewer_app("abc");
    press(&mut app, "l ").await;
    let v = viewer_of(&app, id).unwrap();
    r.check(
        "<Space>",
        v.pending_leader && v.surface.textarea.cursor_pos() == (0, 1),
        "Space starts the leader; the cursor does not move",
    );

    // Insert-mode CTRL-O and CTRL-H belong to the global bindings.
    let (mut app, id) = viewer_app("abc");
    press(&mut app, "A<C-o>").await;
    let v = viewer_of(&app, id).unwrap();
    let back = crate::key_tables::lookup(GLOBAL_KEY_INTERCEPTS, ctrl_event('o'), |_| true);
    r.check(
        "CTRL-O (insert mode)",
        v.surface.vim_state.ctrl_o.is_none()
            && v.surface.content() == "abc"
            && back.map(|e| e.effect) == Some(GlobalEffect::JumpBack),
        "Ctrl-O is the session jumplist; no one-shot normal command",
    );
    let (mut app, id) = viewer_app("abc");
    press(&mut app, "A<C-h>").await;
    let v = viewer_of(&app, id).unwrap();
    let hjkl = crate::key_tables::lookup(GLOBAL_KEY_INTERCEPTS, ctrl_event('h'), |_| true);
    r.check(
        "CTRL-H (insert mode)",
        v.surface.content() == "abc" && hjkl.is_some(),
        "Ctrl-H is the pane focus; no character is deleted",
    );

    let (mut app, id) = viewer_app("abc");
    press(&mut app, "v<C-c>").await;
    let open = viewer_of(&app, id).is_some_and(|v| v.surface.vim_state.visual.is_some());
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (visual mode)", open);
    let (mut app, id) = viewer_app("abc");
    press(&mut app, "A<C-c>").await;
    let open = viewer_of(&app, id)
        .is_some_and(|v| v.surface.mode == PopupMode::Insert && v.surface.content() == "abc");
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (insert mode)", open);

    ctrl_v_is_the_paste(&mut r);
    r.done();
}

// ---- the forms ----

async fn form_app() -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    // A draft an earlier probe autosaved must not seed this form.
    app.create_entity_draft = None;
    crate::overlay::create_entity_form::open_create_entity_form(
        &mut app,
        rsi_common::types::SessionKind::Standard,
        None,
    )
    .await;
    if let OverlayState::CreateEntityForm { focused_field, .. } = &mut app.overlay {
        *focused_field = crate::types::CreateEntityField::Body;
    }
    app
}

fn form_body(app: &App) -> Option<&InputSurface> {
    match &app.overlay {
        OverlayState::CreateEntityForm { body, .. } => Some(body),
        _ => None,
    }
}

/// The Issues workspace with its Create form open on the Title field, in
/// insert mode.
async fn issue_editor_app() -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(0));
    app.tabs[app.active_tab].project_id = Some(Uuid::new_v4());
    app.open_or_focus_issues();
    app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueNew)
        .await;
    assert!(app.issue_editor_open(), "the Create form is open");
    app
}

fn issue_editor_field(app: &App) -> Option<&InputSurface> {
    match app.focused_pane() {
        Some(Pane::Issues(state)) => state.transient.editor.as_ref()?.text.surface(),
        _ => None,
    }
}

fn issue_editor_form(app: &App) -> Option<&crate::types::IssueEditorState> {
    match app.focused_pane() {
        Some(Pane::Issues(state)) => state.transient.editor.as_ref(),
        _ => None,
    }
}

/// The title holds `abc`, with the cursor after it, in insert mode.
fn title_still_typing_abc(app: &App) -> bool {
    issue_editor_field(app).is_some_and(|f| {
        f.content() == "abc" && f.textarea.cursor_pos() == (0, 3) && f.mode == PopupMode::Insert
    })
}

#[tokio::test]
async fn form_rsi_bindings_win() {
    let mut r = Rows::new(VimSurface::Form);

    let mut app = issue_editor_app().await;
    press(&mut app, "abc<Esc>").await;
    let at_rest = issue_editor_field(&app)
        .is_some_and(|f| untouched(f, "abc", (0, 2)) && f.mode == PopupMode::Normal);
    press(&mut app, "?").await;
    r.check(
        "? (Issue editor)",
        at_rest && issue_editor_field(&app).is_some_and(|f| untouched(f, "abc", (0, 2))),
        "at rest in normal mode the Issue editor takes ? before its text field: no backward search line opens there, as it does in every other form",
    );
    r.check(
        "? (Issue editor)",
        matches!(app.overlay, OverlayState::KeybindingsHelp { .. }),
        "at rest in normal mode ? in the Issue editor opens contextual help",
    );

    let mut app = issue_editor_app().await;
    press(&mut app, "abc").await;
    let notices = app.notifications.len();
    press(&mut app, "<C-l>").await;
    r.check(
        "CTRL-L in insert mode (Issue editor)",
        title_still_typing_abc(&app),
        "Ctrl-L typed in insert mode puts no character into the title, which stays in insert mode",
    );
    r.check(
        "CTRL-L in insert mode (Issue editor)",
        app.issue_editor_open() && app.notifications.len() == notices,
        "on a draft that is not stale the editor takes Ctrl-L and does nothing: the form stays and no notice is shown",
    );
    let mut app = issue_editor_app().await;
    press(&mut app, "abc").await;
    if let Some(Pane::Issues(state)) = app.focused_pane_mut()
        && let Some(editor) = state.transient.editor.as_mut()
    {
        editor.stale_conflict = true;
    }
    press(&mut app, "<C-l>").await;
    r.check(
        "CTRL-L in insert mode (Issue editor)",
        issue_editor_form(&app).is_some_and(|e| e.discard_armed && e.title == "abc"),
        "on a stale draft Ctrl-L typed in insert mode is the form's reload: it asks before it discards the dirty draft, and types nothing",
    );

    let mut app = issue_editor_app().await;
    press(&mut app, "abc<Tab>").await;
    r.check(
        "CTRL-I / <Tab> in insert mode (Issue editor)",
        issue_editor_form(&app)
            .is_some_and(|e| e.active_field == 1 && e.title == "abc" && e.body.is_empty()),
        "Tab typed in insert mode moves to the next field of the form; no tab character is typed",
    );
    let mut app = issue_editor_app().await;
    for _ in 0..3 {
        app.push_jumplist(Uuid::new_v4());
    }
    app.jumplist_cursor = 1;
    press(&mut app, "abc<C-i>").await;
    r.check(
        "CTRL-I / <Tab> in insert mode (Issue editor)",
        title_still_typing_abc(&app)
            && issue_editor_form(&app).is_some_and(|e| e.active_field == 0),
        "Ctrl-I as its own key types nothing into the title and does not move to the next field",
    );
    r.check(
        "CTRL-I / <Tab> in insert mode (Issue editor)",
        (app.session_jumplist.len(), app.jumplist_cursor) == (3, 1),
        "Ctrl-I typed in insert mode does not move the session jumplist",
    );

    // CTRL-Q is the owner's: the body ignores it.
    let mut app = form_app().await;
    press(&mut app, "iabc<C-q>").await;
    r.check(
        "CTRL-Q (insert mode)",
        form_body(&app).is_some_and(|b| b.content() == "abc" && b.mode == PopupMode::Insert),
        "insert-mode Ctrl-Q inserts nothing and leaves the body in insert mode",
    );
    let mut app = form_app().await;
    press(&mut app, "iabc<Esc>v<C-q>").await;
    r.check(
        "CTRL-Q (normal and visual mode)",
        form_body(&app).is_some_and(|b| {
            b.content() == "abc"
                && b.vim_state.visual == Some(crate::vim_textarea::VisualMode::Char)
        }),
        "Ctrl-Q starts no block; the charwise selection stays",
    );

    // CTRL-D discards the draft and closes the form.
    let mut app = form_app().await;
    press(&mut app, "iabc<C-d>").await;
    r.check(
        "CTRL-D (insert mode)",
        matches!(app.overlay, OverlayState::None) && app.create_entity_draft.is_none(),
        "Ctrl-D discards the draft and closes the form; no dedent",
    );

    let mut app = form_app().await;
    press(&mut app, "iabc<Esc>v<C-c>").await;
    let open = form_body(&app).is_some_and(|b| b.vim_state.visual.is_some());
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (visual mode)", open);
    let mut app = form_app().await;
    press(&mut app, "iabc<C-c>").await;
    let open = form_body(&app).is_some_and(|b| b.mode == PopupMode::Insert && b.content() == "abc");
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (insert mode)", open);

    ctrl_v_is_the_paste(&mut r);
    r.done();
}

// ---- the prompt creator ----

fn creator_app(text: &str) -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.prompt_creator_viewer = Some(crate::types::FileViewerState::new(
        std::path::PathBuf::from("/tmp/vim-conflict-prompt.md"),
        text.to_string(),
    ));
    app.prompt_creator_state.editing = true;
    app
}

fn creator_app_with_the_creator_pane_focused(text: &str) -> Box<App> {
    let mut app = creator_app(text);
    *app.focused_pane_mut().unwrap() = Pane::PromptCreator;
    app
}

async fn creator_press(app: &mut App, keys: &str) {
    for key in parse(keys) {
        crate::prompt_creator_keys::handle_prompt_creator_key(app, key).await;
    }
}

#[tokio::test]
async fn prompt_creator_rsi_bindings_win() {
    let mut r = Rows::new(VimSurface::PromptCreator);

    let mut app = creator_app("abc");
    creator_press(&mut app, "qa").await;
    r.check(
        "q",
        !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
        "q closes the prompt editor; no macro recording",
    );
    let mut app = creator_app("abc");
    creator_press(&mut app, "A<C-q>").await;
    r.check(
        "CTRL-Q (insert mode)",
        !app.prompt_creator_state.editing,
        "insert-mode Ctrl-Q closes the prompt editor",
    );
    let mut app = creator_app("abc");
    creator_press(&mut app, "<C-q>").await;
    let normal_closes = !app.prompt_creator_state.editing;
    let mut app = creator_app("abc");
    creator_press(&mut app, "v<C-q>").await;
    r.check(
        "CTRL-Q (normal and visual mode)",
        normal_closes && !app.prompt_creator_state.editing,
        "Ctrl-Q closes the prompt editor in normal and visual mode, no block",
    );

    let mut app = creator_app("abc");
    creator_press(&mut app, "v").await;
    press(&mut app, "<C-c>").await;
    let open = app
        .prompt_creator_viewer
        .as_ref()
        .is_some_and(|v| v.surface.vim_state.visual.is_some());
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (visual mode)", open);
    let mut app = creator_app("abc");
    creator_press(&mut app, "A").await;
    press(&mut app, "<C-c>").await;
    let open = app
        .prompt_creator_viewer
        .as_ref()
        .is_some_and(|v| v.surface.mode == PopupMode::Insert && v.surface.content() == "abc");
    ctrl_c_shows_the_hint(&mut r, &app, "CTRL-C (insert mode)", open);

    let still_typing_abc = |app: &App| {
        app.prompt_creator_viewer.as_ref().is_some_and(|v| {
            v.surface.content() == "abc"
                && v.surface.textarea.cursor_pos() == (0, 3)
                && v.surface.mode == PopupMode::Insert
        })
    };
    let mut app = creator_app_with_the_creator_pane_focused("abc");
    let creator = app.active_tab().focused_pane;
    app.split_focused(crate::types::SplitDirection::Vertical);
    press(&mut app, "A<C-l>").await;
    r.check(
        "CTRL-L in insert mode (prompt editor)",
        still_typing_abc(&app),
        "Ctrl-L typed in insert mode puts no character into the prompt, which stays in insert mode",
    );
    r.check(
        "CTRL-L in insert mode (prompt editor)",
        app.active_tab().focused_pane == creator,
        "Ctrl-L typed in insert mode does not move the pane focus",
    );
    press(&mut app, "<Esc><C-l>").await;
    r.check(
        "CTRL-L in insert mode (prompt editor)",
        app.active_tab().focused_pane != creator,
        "at rest in normal mode Ctrl-L moves the pane focus",
    );

    let mut app = creator_app_with_the_creator_pane_focused("abc");
    for _ in 0..3 {
        app.push_jumplist(Uuid::new_v4());
    }
    app.jumplist_cursor = 1;
    press(&mut app, "A<C-i>").await;
    r.check(
        "CTRL-I in insert mode (prompt editor)",
        still_typing_abc(&app),
        "Ctrl-I as its own key types nothing into the prompt, which stays in insert mode",
    );
    r.check(
        "CTRL-I in insert mode (prompt editor)",
        (app.session_jumplist.len(), app.jumplist_cursor) == (3, 1),
        "Ctrl-I typed in insert mode does not move the session jumplist",
    );

    ctrl_v_is_the_paste(&mut r);
    r.done();
}

// ---- the question modal ----

fn question_app(mode: PopupMode) -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    let mut textarea = ratatui_textarea::TextArea::default();
    textarea.set_cursor_line_style(ratatui::style::Style::default());
    app.overlay = OverlayState::QuestionModal {
        session_id: Uuid::new_v4(),
        publication_id: Some(Uuid::new_v4()),
        notice: None,
        questions: vec![rsi_common::types::QuestionItem {
            question: "free-text question".to_string(),
            header: "header".to_string(),
            options: Vec::new(),
            multi_select: false,
        }],
        current_question: 0,
        cursor: vec![0],
        selections: vec![crate::types::QuestionSelection::Single(None)],
        textarea: Box::new(textarea),
        mode,
        pending_operator: None,
    };
    app
}

#[tokio::test]
async fn question_modal_rsi_bindings_win() {
    let mut r = Rows::new(VimSurface::QuestionModal);

    let mut app = question_app(PopupMode::Normal);
    press(&mut app, "q").await;
    r.check(
        "q",
        !matches!(app.overlay, OverlayState::QuestionModal { .. }),
        "q closes the question modal; no macro recording",
    );

    for (mode, keys, key) in [
        (PopupMode::Normal, "<C-c>", "CTRL-C (visual mode)"),
        (PopupMode::Insert, "<C-c>", "CTRL-C (insert mode)"),
    ] {
        let mut app = question_app(mode);
        press(&mut app, keys).await;
        let open = matches!(app.overlay, OverlayState::QuestionModal { .. });
        ctrl_c_shows_the_hint(&mut r, &app, key, open);
    }

    ctrl_v_is_the_paste(&mut r);
    r.done();
}
