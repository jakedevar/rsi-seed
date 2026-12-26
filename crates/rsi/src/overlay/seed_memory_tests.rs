//! The Memory pop-up on a drawn screen, against the memory stub daemon:
//! opened by its command, its rows at three sizes, each filter key with the
//! request it sends, and what it says of a list that is empty, being read,
//! not read, or answered late.

use super::apply_seed_memory_read;
use crate::app::App;
use crate::app::app_test_helpers as helpers;
use crate::seed_memory::fixtures::{PROJECT, item, one_of_each};
use crate::seed_memory_stub::{MemoryStub, Write};
use crate::types::OverlayState;
use chrono::{Duration, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use rsi_common::seed_memory::{SeedMemoryItem, SeedMemoryKind};
use serde_json::{Value, json};

const FILTER_HINTS: &str = "s scope  ·  t kind  ·  h history  ·  r read again";
const MOVE_HINTS: &str = "j/k select  ·  a new note  ·  c correct  ·  d delete  ·  Esc close";
const WIDE_MOVE_HINTS: &str =
    "j/k select  ·  Ctrl-D/U scroll  ·  a new note  ·  c correct  ·  d delete  ·  Esc close";

/// One item of each kind and state, with the times of the two unverified
/// ones counted from now: nine days left, and expired a day ago.
fn items_now() -> Vec<SeedMemoryItem> {
    let now = Utc::now();
    let mut items = one_of_each();
    items[1].expires_at = Some((now + Duration::days(9) + Duration::hours(12)).to_rfc3339());
    items[2].expires_at = Some((now - Duration::days(1)).to_rfc3339());
    items
}

async fn stub_with(items: Vec<SeedMemoryItem>) -> MemoryStub {
    let stub = MemoryStub::start(items).await;
    stub.set_now(Utc::now());
    stub
}

fn project(name: &str) -> rsi_common::types::Project {
    serde_json::from_value(json!({
        "id": PROJECT,
        "name": name,
        "path": null,
        "description": null,
        "color": "#89b4fa",
        "created_at": "2026-12-20T10:00:00Z",
        "updated_at": "2026-12-20T10:00:00Z",
    }))
    .expect("a project")
}

/// A connected one-session app on `stub` that knows the project `seedling`
/// and stands in no project.
async fn app_on(stub: &MemoryStub) -> App {
    let mut app = helpers::with_session_list(1);
    app.client = stub.client();
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;
    app.projects = vec![project("seedling")];
    app
}

/// Put the terminal's active tab in the project `seedling`.
fn stand_in_the_project(app: &mut App) {
    let tab = app.active_tab;
    app.tabs[tab].project_id = Some(PROJECT);
}

async fn press(app: &mut App, code: KeyCode) {
    crate::event::step_once(app, KeyEvent::new(code, KeyModifiers::NONE)).await;
}

async fn press_char(app: &mut App, key: char) {
    press(app, KeyCode::Char(key)).await;
}

/// Type `:memory` and Enter.
async fn open(app: &mut App) {
    for key in ":memory".chars() {
        press_char(app, key).await;
    }
    press(app, KeyCode::Enter).await;
}

/// Takes the next answer of a list read and puts it into the pop-up, as the
/// event loop does. `false` when the pop-up dropped it.
async fn settle(app: &mut App) -> bool {
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        app.seed_memory_rx.recv(),
    )
    .await
    .expect("the read ends")
    .expect("an answer");
    apply_seed_memory_read(app, read)
}

fn screen(app: &mut App, (width, height): (u16, u16)) -> Vec<Vec<char>> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .flat_map(|x| buffer[(x, y)].symbol().chars())
                .collect()
        })
        .collect()
}

/// The rows the pop-up draws between its borders, each without the blanks
/// at its end. Nothing of the screen behind it.
fn view(app: &mut App, size: (u16, u16)) -> Vec<String> {
    view_of(app, size, "┌ Memory ")
}

/// The rows of the delete question, read as [`view`] reads the pop-up.
fn question(app: &mut App, size: (u16, u16)) -> Vec<String> {
    view_of(app, size, "┌ Delete memory ")
}

fn view_of(app: &mut App, size: (u16, u16), corner: &str) -> Vec<String> {
    let rows = screen(app, size);
    let title: Vec<char> = corner.chars().collect();
    let (top, left) = rows
        .iter()
        .enumerate()
        .find_map(|(y, row)| {
            row.windows(title.len())
                .position(|cells| cells == title.as_slice())
                .map(|x| (y, x))
        })
        .expect("the box is drawn");
    let right = rows[top]
        .iter()
        .rposition(|cell| *cell == '┐')
        .expect("the pop-up's corner");
    rows[top + 1..]
        .iter()
        .take_while(|row| row[left] == '│')
        .map(|row| {
            let inside: String = row[left + 2..right].iter().collect();
            inside.trim_end().to_string()
        })
        .collect()
}

/// A separator row: `label`, then the line to the pop-up's edge.
fn separator(label: &str, width: usize) -> String {
    format!("{label}{}", "─".repeat(width - label.chars().count()))
}

fn list_requests(stub: &MemoryStub) -> Vec<Value> {
    stub.params_of("SeedMemoryList")
}

/// Waits until the stub has seen `count` list requests.
async fn lists_seen(stub: &MemoryStub, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while list_requests(stub).len() < count {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the list request reaches the stub");
}

/// The list request of a scope, the kinds and the history, as the stub saw
/// it.
fn request(scope: Option<Value>, kinds: Option<Value>, history: bool) -> Value {
    let mut request = json!({
        "include_expired": history,
        "include_superseded": history,
        "include_deleted_stubs": history,
        "limit": 101,
    });
    if let Some(scope) = scope {
        request["scope"] = scope;
    }
    if let Some(kinds) = kinds {
        request["kinds"] = kinds;
    }
    request
}

#[tokio::test]
async fn the_pop_up_lists_one_item_of_each_kind_and_state_and_reads_the_selected_one_whole() {
    let stub = stub_with(items_now()).await;
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    assert_eq!(view(&mut app, (80, 24))[1], "Reading the list…");
    assert!(settle(&mut app).await);
    press_char(&mut app, 'h').await;
    assert!(settle(&mut app).await);

    let detail = [
        "The build runs on the hub.",
        "Never on the laptop.",
        "",
        "id: 1111aaaa-0000-0000-0000-000000000000",
        "kind: fact",
        "state: verified",
        "scope: personal",
        "written by: operator",
        "verified by: operator",
        "verified how: operator_direct",
        "verified at: 2026-12-20T10:00:00.000000000Z",
        "created: 2026-12-20T10:00:00.000000000Z",
    ];
    let cards = [
        "▸ [fact]        verified             personal",
        "    The build runs on the hub.…",
        "  [decision]    unverified, 9d left  seedling",
        "    Ship the terminal first",
        "  [obligation]  expired              personal",
        "    Answer the hub by Friday",
        "  [fact]        superseded           personal",
        "    The build runs on the laptop.",
    ];

    let mut small = vec![
        "Scope [all]  ·  Kind [all]  ·  History [on]".to_string(),
        "5 items".to_string(),
    ];
    small.extend(cards[..6].iter().map(|row| (*row).to_string()));
    small.push(separator(
        "── 1 of 5 ── rows 1 to 9 of 12, Ctrl-D/U scroll ",
        72,
    ));
    small.extend(detail[..9].iter().map(|row| (*row).to_string()));
    small.push(FILTER_HINTS.to_string());
    small.push(MOVE_HINTS.to_string());
    assert_eq!(view(&mut app, (80, 24)), small);

    let mut large = vec![
        "Scope [all]  ·  Kind [all]  ·  History [on]".to_string(),
        "5 items".to_string(),
    ];
    large.extend(cards.iter().map(|row| (*row).to_string()));
    large.push(separator("── 1 of 5 ", 96));
    large.extend(detail.iter().map(|row| (*row).to_string()));
    large.extend(std::iter::repeat_n(String::new(), 3));
    large.push(FILTER_HINTS.to_string());
    large.push(WIDE_MOVE_HINTS.to_string());
    assert_eq!(view(&mut app, (120, 40)), large);
}

#[tokio::test]
async fn the_keys_move_the_selection_scroll_the_selected_item_and_close() {
    let stub = stub_with(items_now()).await;
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    assert!(settle(&mut app).await);
    press_char(&mut app, 'h').await;
    assert!(settle(&mut app).await);

    crate::event::step_once(
        &mut app,
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
    )
    .await;
    let scrolled = view(&mut app, (80, 24));
    assert_eq!(
        scrolled[8],
        separator("── 1 of 5 ── rows 4 to 12 of 12, Ctrl-D/U scroll ", 72)
    );
    assert_eq!(scrolled[9], "id: 1111aaaa-0000-0000-0000-000000000000");
    assert_eq!(scrolled[17], "created: 2026-12-20T10:00:00.000000000Z");

    press_char(&mut app, 'j').await;
    let second = view(&mut app, (80, 24));
    assert_eq!(second[2], "  [fact]        verified             personal");
    assert_eq!(second[4], "▸ [decision]    unverified, 9d left  seedling");
    assert_eq!(second[9], "Ship the terminal first");
    assert_eq!(second[11], "id: 2222bbbb-0000-0000-0000-000000000000");
    assert_eq!(
        second[14],
        "scope: project seedling (00000000-0000-0000-0000-00000000beef)"
    );
    assert_eq!(
        second[15..18],
        [
            "written by: agent, model fable-test, session",
            "00000000-0000-0000-0000-0000000a11ce",
            "source: session 00000000-0000-0000-0000-0000000a11ce, event 12, bytes 40",
        ]
    );

    press_char(&mut app, 'G').await;
    let last = view(&mut app, (80, 24));
    assert_eq!(
        last[2..8],
        [
            "  [obligation]  expired              personal",
            "    Answer the hub by Friday",
            "  [fact]        superseded           personal",
            "    The build runs on the laptop.",
            "▸ [decision]    deleted              personal",
            "    (text erased)",
        ]
    );
    assert_eq!(
        last[8],
        separator("── 5 of 5 ── rows 1 to 9 of 11, Ctrl-D/U scroll ", 72)
    );
    assert_eq!(last[9], "(text erased)");
    assert_eq!(last[13], "state: deleted");
    assert_eq!(last[17], "verified at: 2026-12-20T10:00:00.000000000Z");

    press_char(&mut app, 'k').await;
    press(&mut app, KeyCode::Up).await;
    assert_eq!(
        view(&mut app, (80, 24))[6],
        "▸ [obligation]  expired              personal"
    );
    press_char(&mut app, 'g').await;
    assert_eq!(
        view(&mut app, (80, 24))[2],
        "▸ [fact]        verified             personal"
    );

    press(&mut app, KeyCode::Esc).await;
    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(
        list_requests(&stub).len(),
        2,
        "no key but a filter and r reads the list"
    );
}

#[tokio::test]
async fn each_filter_key_shows_its_filter_and_reads_the_list_with_it() {
    let stub = stub_with(items_now()).await;
    let mut app = app_on(&stub).await;
    stand_in_the_project(&mut app);
    open(&mut app).await;
    assert!(settle(&mut app).await);
    assert_eq!(
        view(&mut app, (80, 24))[..2],
        ["Scope [all]  ·  Kind [all]  ·  History [off]", "2 items"]
    );

    let mut heads = Vec::new();
    for key in ['s', 's', 's', 't', 't', 't', 't', 'h', 'h'] {
        press_char(&mut app, key).await;
        assert!(settle(&mut app).await);
        heads.push(view(&mut app, (80, 24))[0].clone());
    }
    assert_eq!(
        heads,
        [
            "Scope [personal]  ·  Kind [all]  ·  History [off]",
            "Scope [project: seedling]  ·  Kind [all]  ·  History [off]",
            "Scope [all]  ·  Kind [all]  ·  History [off]",
            "Scope [all]  ·  Kind [fact]  ·  History [off]",
            "Scope [all]  ·  Kind [decision]  ·  History [off]",
            "Scope [all]  ·  Kind [obligation]  ·  History [off]",
            "Scope [all]  ·  Kind [all]  ·  History [off]",
            "Scope [all]  ·  Kind [all]  ·  History [on]",
            "Scope [all]  ·  Kind [all]  ·  History [off]",
        ]
    );
    assert_eq!(
        list_requests(&stub),
        [
            request(None, None, false),
            request(Some(json!({"kind": "personal"})), None, false),
            request(
                Some(json!({"kind": "project", "project_id": PROJECT})),
                None,
                false
            ),
            request(None, None, false),
            request(None, Some(json!(["fact"])), false),
            request(None, Some(json!(["decision"])), false),
            request(None, Some(json!(["obligation"])), false),
            request(None, None, false),
            request(None, None, true),
            request(None, None, false),
        ]
    );

    press_char(&mut app, 'r').await;
    assert!(settle(&mut app).await);
    assert_eq!(list_requests(&stub).len(), 11, "r reads the list again");
}

#[tokio::test]
async fn without_a_current_project_the_scope_is_all_or_personal_and_the_selection_keeps_its_item() {
    let stub = stub_with(items_now()).await;
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    assert!(settle(&mut app).await);
    press_char(&mut app, 's').await;
    assert!(settle(&mut app).await);
    press_char(&mut app, 's').await;
    assert!(settle(&mut app).await);
    assert_eq!(
        view(&mut app, (80, 24))[0],
        "Scope [all]  ·  Kind [all]  ·  History [off]"
    );
    assert_eq!(
        list_requests(&stub)[1..],
        [
            request(Some(json!({"kind": "personal"})), None, false),
            request(None, None, false)
        ]
    );

    press_char(&mut app, 'j').await;
    assert_eq!(
        view(&mut app, (80, 24))[4],
        "▸ [decision]    unverified, 9d left  seedling"
    );
    let mut with_a_newer_one = items_now();
    with_a_newer_one.insert(0, item(0x9999 << 112, SeedMemoryKind::Fact, "A newer fact"));
    stub.set_items(with_a_newer_one);
    press_char(&mut app, 'r').await;
    assert!(settle(&mut app).await);
    assert_eq!(
        view(&mut app, (80, 24))[1..8],
        [
            "3 items",
            "  [fact]        verified             personal",
            "    A newer fact",
            "  [fact]        verified             personal",
            "    The build runs on the hub.…",
            "▸ [decision]    unverified, 9d left  seedling",
            "    Ship the terminal first",
        ],
        "the selection is on the item it stood on, one row further down"
    );

    press_char(&mut app, 't').await;
    assert!(settle(&mut app).await);
    assert_eq!(
        view(&mut app, (80, 24))[..6],
        [
            "Scope [all]  ·  Kind [fact]  ·  History [off]",
            "2 items",
            "  [fact]        verified  personal",
            "    A newer fact",
            "▸ [fact]        verified  personal",
            "    The build runs on the hub.…",
        ],
        "a list without the item leaves the selection on the last row it can stand on"
    );
}

#[tokio::test]
async fn an_empty_list_says_so_with_its_filters() {
    let stub = stub_with(Vec::new()).await;
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    assert!(settle(&mut app).await);
    press_char(&mut app, 's').await;
    assert!(settle(&mut app).await);
    press_char(&mut app, 't').await;
    assert!(settle(&mut app).await);
    let rows = view(&mut app, (80, 24));
    assert_eq!(
        rows[..3],
        [
            "Scope [personal]  ·  Kind [fact]  ·  History [off]",
            "0 items",
            "No memory item with scope personal, kind fact, history off.",
        ]
    );
    assert_eq!(rows[18..], [FILTER_HINTS, MOVE_HINTS]);
}

#[tokio::test]
async fn a_read_that_failed_says_so_in_the_daemons_words_and_keeps_what_was_shown() {
    let stub = stub_with(items_now()).await;
    stub.refuse_lists(1);
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    assert!(settle(&mut app).await);
    assert_eq!(
        view(&mut app, (80, 24))[1..3],
        [
            "The list could not be read: RPC error (-32000): memory store busy. r",
            "reads it again.",
        ]
    );

    press_char(&mut app, 'r').await;
    assert_eq!(view(&mut app, (80, 24))[1], "Reading the list…");
    assert!(settle(&mut app).await);
    assert_eq!(view(&mut app, (80, 24))[1], "2 items");

    stub.refuse_lists(1);
    press_char(&mut app, 'r').await;
    assert_eq!(
        view(&mut app, (80, 24))[1],
        "2 items  ·  reading the list again…"
    );
    assert!(settle(&mut app).await);
    let rows = view(&mut app, (80, 24));
    assert_eq!(
        rows[1..7],
        [
            "The list could not be read again: RPC error (-32000): memory store busy.",
            "Shown: the last list read, 2 items. r reads it again.",
            "▸ [fact]        verified             personal",
            "    The build runs on the hub.…",
            "  [decision]    unverified, 9d left  seedling",
            "    Ship the terminal first",
        ]
    );
}

#[tokio::test]
async fn an_answer_older_than_the_newest_request_is_dropped() {
    let stub = stub_with(items_now()).await;
    let gate = stub.hold_next_list();
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    lists_seen(&stub, 1).await;
    press_char(&mut app, 't').await;
    assert!(
        settle(&mut app).await,
        "the newest request's answer is taken"
    );
    let shown = view(&mut app, (80, 24));
    assert_eq!(
        shown[..4],
        [
            "Scope [all]  ·  Kind [fact]  ·  History [off]",
            "1 item",
            "▸ [fact]        verified  personal",
            "    The build runs on the hub.…",
        ]
    );

    gate.notify_one();
    assert!(
        !settle(&mut app).await,
        "the answer of the first request came after the second request and is dropped"
    );
    assert_eq!(view(&mut app, (80, 24)), shown);
    assert_eq!(
        list_requests(&stub),
        [
            request(None, None, false),
            request(None, Some(json!(["fact"])), false)
        ]
    );
}

#[tokio::test]
async fn a_list_the_daemon_cut_says_so() {
    let many = (1..=101u128)
        .map(|n| item(n << 96, SeedMemoryKind::Fact, &format!("fact {n}")))
        .collect();
    let stub = stub_with(many).await;
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    assert!(settle(&mut app).await);
    let rows = view(&mut app, (120, 40));
    assert_eq!(
        rows[1],
        "100 items  ·  the list is cut at 100, there are more: narrow it with s or t"
    );
    press_char(&mut app, 'G').await;
    let rows = view(&mut app, (120, 40));
    assert_eq!(
        rows[8..10],
        ["▸ [fact]        verified  personal", "    fact 100"]
    );
    assert_eq!(rows[10], separator("── 100 of 100 ", 96));
}

#[tokio::test]
async fn at_60_columns_a_long_row_ends_with_its_mark_and_the_text_is_read_whole() {
    let text = "The seed keeps one memory layer for the operator and one for each project, \
                and an agent's note stays unverified until the operator confirms it.";
    let stub = stub_with(vec![item(0xabcd << 112, SeedMemoryKind::Decision, text)]).await;
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    assert!(settle(&mut app).await);
    let rows = view(&mut app, (60, 24));
    assert_eq!(
        rows[..8],
        [
            "Scope [all]  ·  Kind [all]  ·  History [off]",
            "1 item",
            "▸ [decision]    verified  personal",
            "    The seed keeps one memory layer for the operato…",
            separator("── 1 of 1 ", 52).as_str(),
            "The seed keeps one memory layer for the operator and",
            "one for each project, and an agent's note stays",
            "unverified until the operator confirms it.",
        ]
    );
    assert!(rows.iter().all(|row| row.chars().count() <= 52));
    assert_eq!(
        rows[18..],
        [
            FILTER_HINTS,
            "a new note  ·  c correct  ·  d delete  ·  Esc close"
        ]
    );
}

#[tokio::test]
async fn a_daemon_that_does_not_serve_the_memory_gets_the_not_served_notice_and_no_request() {
    let stub = stub_with(items_now()).await;
    stub.serve_only(Some(&["GetDaemonCapabilities", "ListProjects"]));
    let mut app = app_on(&stub).await;
    app.client
        .get_daemon_capabilities()
        .await
        .expect("capabilities");
    open(&mut app).await;
    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(
        helpers::notification_texts(&app),
        ["this daemon does not serve it"]
    );
    assert_eq!(list_requests(&stub), Vec::<Value>::new());
}

const FACT_ID: &str = "1111aaaa-0000-0000-0000-000000000000";
const INTRO: [&str; 2] = [
    "Ctrl-S saves the text below as a new item of yours, verified. The item",
    "it replaces is kept as superseded.",
];
const FORM_HINTS: &str = "INSERT  ·  Ctrl-S save  ·  Esc cancel";
const CORRECTION_NOT_CONFIRMED: &str = "Memory correction not confirmed by the daemon \
     (Connection closed by daemon); reading the list again";
const DELETION_NOT_CONFIRMED: &str = "Memory deletion not confirmed by the daemon \
     (Connection closed by daemon); reading the list again";

async fn ctrl(app: &mut App, key: char) {
    crate::event::step_once(
        app,
        KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL),
    )
    .await;
}

async fn type_text(app: &mut App, text: &str) {
    for key in text.chars() {
        press_char(app, key).await;
    }
}

/// The newest notice the terminal holds.
fn last_notice(app: &App) -> String {
    helpers::notification_texts(app)
        .last()
        .cloned()
        .unwrap_or_default()
}

/// Dismisses every notice the terminal holds. Two short notices of one kind
/// within half a second are shown as one with a count (`(2) …`); a test that
/// reads the next notice alone starts from none.
fn dismiss_the_notices(app: &mut App) {
    app.notifications.clear();
}

/// An app on `stub` with the pop-up open and its first list read.
async fn opened_on(stub: &MemoryStub) -> App {
    let mut app = app_on(stub).await;
    open(&mut app).await;
    assert!(settle(&mut app).await);
    app
}

fn writes(stub: &MemoryStub) -> Vec<Value> {
    stub.params_of("SeedMemoryCorrect")
}

fn deletions(stub: &MemoryStub) -> Vec<Value> {
    stub.params_of("SeedMemoryDelete")
}

#[tokio::test]
async fn a_correction_sends_the_id_and_the_text_and_the_selection_goes_to_the_new_item() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'c').await;
    let form = view(&mut app, (80, 24));
    assert_eq!(
        form[..5],
        [
            "Correct 1111aaaa  ·  [fact]  ·  personal",
            INTRO[0],
            INTRO[1],
            "",
            "The build runs on the hub.",
        ]
    );
    assert!(form[5].starts_with("Never on the laptop."), "{}", form[5]);
    assert_eq!(form[19], FORM_HINTS);

    type_text(&mut app, " Always.").await;
    assert!(
        view(&mut app, (80, 24))[5].starts_with("Never on the laptop. Always."),
        "what is typed is drawn"
    );
    ctrl(&mut app, 's').await;
    assert_eq!(
        writes(&stub),
        [json!({
            "target_id": FACT_ID,
            "text": "The build runs on the hub.\nNever on the laptop. Always.",
        })],
        "the kind and the scope are left to the daemon"
    );
    assert_eq!(
        last_notice(&app),
        "Memory corrected: c0de0001 replaces 1111aaaa"
    );
    assert!(settle(&mut app).await, "the list is read again");
    let rows = view(&mut app, (80, 24));
    assert_eq!(
        rows[..4],
        [
            "Scope [all]  ·  Kind [all]  ·  History [off]",
            "2 items",
            "▸ [fact]        verified             personal",
            "    The build runs on the hub.…",
        ]
    );
    assert_eq!(rows[10], "id: c0de0001-0000-0000-0000-000000000000");
    assert_eq!(list_requests(&stub).len(), 2);
}

#[tokio::test]
async fn a_correction_the_daemon_refuses_keeps_the_form_open_with_the_daemons_words() {
    let stub = stub_with(items_now()).await;
    stub.script(&[
        Write::Refused(
            "memory_text_invalid",
            "memory text must not contain NUL bytes",
        ),
        Write::Refused(
            "personal_memory_contains_project_content",
            "personal memory names the project seedling",
        ),
    ]);
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'c').await;
    type_text(&mut app, " Typed.").await;
    ctrl(&mut app, 's').await;
    let refused = view(&mut app, (80, 24));
    assert_eq!(refused[0], "Correct 1111aaaa  ·  [fact]  ·  personal");
    assert!(refused[5].starts_with("Never on the laptop. Typed."));
    assert_eq!(
        refused[18],
        "memory_text_invalid: memory text must not contain NUL bytes"
    );

    ctrl(&mut app, 's').await;
    let refused = view(&mut app, (80, 24));
    assert!(refused[5].starts_with("Never on the laptop. Typed."));
    assert_eq!(
        refused[17..19],
        [
            "personal_memory_contains_project_content: personal memory names the",
            "project seedling",
        ]
    );
    assert_eq!(writes(&stub).len(), 2);
    assert_eq!(list_requests(&stub).len(), 1, "a refusal reads no list");
    assert_eq!(stub.items().len(), 5, "no item was written");
    assert_eq!(
        stub.items()[0].text,
        "The build runs on the hub.\nNever on the laptop."
    );

    press(&mut app, KeyCode::Esc).await;
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(
        view(&mut app, (80, 24))[0],
        "Scope [all]  ·  Kind [all]  ·  History [off]",
        "Esc leaves insert mode, then cancels the form"
    );
}

#[tokio::test]
async fn a_blank_text_and_one_over_the_bound_are_not_sent_and_say_why() {
    let long = "x".repeat(4090);
    let stub = stub_with(vec![
        item(0x1111 << 112, SeedMemoryKind::Fact, "Short fact"),
        item(0x2222 << 112, SeedMemoryKind::Fact, &long),
    ])
    .await;
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'c').await;
    press(&mut app, KeyCode::Esc).await;
    type_text(&mut app, "dd").await;
    ctrl(&mut app, 's').await;
    let blank = view(&mut app, (80, 24));
    assert_eq!(blank[0], "Correct 11110000  ·  [fact]  ·  personal");
    assert_eq!(blank[18], "Not sent: memory text must not be blank.");

    press(&mut app, KeyCode::Esc).await;
    press_char(&mut app, 'j').await;
    press_char(&mut app, 'c').await;
    type_text(&mut app, "0123456789").await;
    ctrl(&mut app, 's').await;
    let over = view(&mut app, (80, 24));
    assert_eq!(over[0], "Correct 22220000  ·  [fact]  ·  personal");
    assert_eq!(over[18], "Not sent: memory text exceeds 4096 UTF-8 bytes.");
    assert_eq!(writes(&stub), Vec::<Value>::new());
}

#[tokio::test]
async fn a_correction_whose_answer_is_lost_is_not_sent_again_and_the_list_settles_it() {
    let stub = stub_with(items_now()).await;
    stub.script(&[Write::StoredThenLost]);
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'c').await;
    type_text(&mut app, " Always.").await;
    ctrl(&mut app, 's').await;
    assert_eq!(last_notice(&app), CORRECTION_NOT_CONFIRMED);
    let held = view(&mut app, (80, 24));
    assert_eq!(held[0], "Correct 1111aaaa  ·  [fact]  ·  personal");
    assert!(held[5].starts_with("Never on the laptop. Always."));
    assert_eq!(
        held[17..19],
        [
            "Memory correction not confirmed by the daemon (Connection closed by",
            "daemon); reading the list again",
        ]
    );

    ctrl(&mut app, 's').await;
    assert_eq!(
        view(&mut app, (80, 24))[17..19],
        [
            "Not sent again: the daemon did not confirm the last save. The list is",
            "being read to see what the daemon holds.",
        ]
    );
    assert_eq!(writes(&stub).len(), 1, "no second write of the same form");

    assert!(settle(&mut app).await);
    assert_eq!(
        last_notice(&app),
        "Memory 1111aaaa: the daemon holds the correction as c0de0001"
    );
    let rows = view(&mut app, (80, 24));
    assert_eq!(
        rows[..3],
        [
            "Scope [all]  ·  Kind [all]  ·  History [off]",
            "2 items",
            "▸ [fact]        verified             personal",
        ]
    );
    assert_eq!(rows[10], "id: c0de0001-0000-0000-0000-000000000000");
    assert_eq!(writes(&stub).len(), 1);
    assert_eq!(
        list_requests(&stub).len(),
        2,
        "one list after the lost answer"
    );
}

#[tokio::test]
async fn a_lost_correction_the_daemon_did_not_store_can_be_sent_again_once_the_list_shows_it() {
    let stub = stub_with(items_now()).await;
    stub.script(&[Write::Lost]);
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'c').await;
    type_text(&mut app, " Always.").await;
    ctrl(&mut app, 's').await;
    assert_eq!(last_notice(&app), CORRECTION_NOT_CONFIRMED);
    assert!(settle(&mut app).await);
    let open = view(&mut app, (80, 24));
    assert_eq!(open[0], "Correct 1111aaaa  ·  [fact]  ·  personal");
    assert!(open[5].starts_with("Never on the laptop. Always."));
    assert_eq!(
        open[17..19],
        [
            "The daemon still lists this item with its old text: the correction was",
            "not stored. Ctrl-S sends it again.",
        ]
    );
    assert_eq!(writes(&stub).len(), 1);

    ctrl(&mut app, 's').await;
    assert_eq!(writes(&stub).len(), 2);
    assert_eq!(
        last_notice(&app),
        "Memory corrected: c0de0001 replaces 1111aaaa"
    );
    assert!(settle(&mut app).await);
    assert_eq!(view(&mut app, (80, 24))[1], "2 items");
}

#[tokio::test]
async fn a_deletion_asks_first_and_only_yes_sends_it() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'd').await;
    assert_eq!(
        question(&mut app, (80, 24)),
        [
            "Delete this memory? Its text is erased and cannot be brought",
            "back.",
            "",
            "\"The build runs on the hub.…\"",
            "",
            "▸ No      Yes",
            "y delete  ·  n/Esc keep  ·  Tab switch  ·  Enter choose",
        ]
    );
    for keep in [KeyCode::Char('n'), KeyCode::Esc, KeyCode::Enter] {
        press(&mut app, keep).await;
        assert_eq!(
            view(&mut app, (80, 24))[1],
            "2 items",
            "the question is gone"
        );
        assert!(matches!(
            &app.overlay,
            OverlayState::SeedMemory(inspector) if inspector.deleting.is_none()
        ));
        press_char(&mut app, 'd').await;
    }
    assert_eq!(deletions(&stub), Vec::<Value>::new());

    press(&mut app, KeyCode::Tab).await;
    assert_eq!(question(&mut app, (80, 24))[5], "  No    ▸ Yes");
    press(&mut app, KeyCode::Enter).await;
    assert_eq!(deletions(&stub), [json!({"id": FACT_ID})]);
    assert_eq!(
        last_notice(&app),
        "Memory 1111aaaa deleted: its text is erased"
    );
    assert!(settle(&mut app).await, "the list is read again");
    assert_eq!(
        view(&mut app, (80, 24))[1..3],
        ["1 item", "▸ [decision]    unverified, 9d left  seedling"]
    );

    dismiss_the_notices(&mut app);
    press_char(&mut app, 'd').await;
    press_char(&mut app, 'y').await;
    assert_eq!(deletions(&stub).len(), 2);
    assert_eq!(
        last_notice(&app),
        "Memory 2222bbbb deleted: its text is erased"
    );
    assert!(settle(&mut app).await);
    assert_eq!(view(&mut app, (80, 24))[1], "0 items");
}

#[tokio::test]
async fn a_deletion_says_when_the_item_was_already_deleted_and_when_no_answer_came() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_on(&stub).await;
    let mut held = items_now();
    held[0] = one_of_each().remove(4);
    held[0].id = one_of_each()[0].id;
    stub.set_items(held);
    press_char(&mut app, 'd').await;
    press_char(&mut app, 'y').await;
    assert_eq!(last_notice(&app), "Memory 1111aaaa was already deleted");
    assert!(settle(&mut app).await);
    assert_eq!(view(&mut app, (80, 24))[1], "1 item");

    stub.script(&[Write::Lost]);
    dismiss_the_notices(&mut app);
    press_char(&mut app, 'd').await;
    press_char(&mut app, 'y').await;
    assert_eq!(last_notice(&app), DELETION_NOT_CONFIRMED);
    assert_eq!(deletions(&stub).len(), 2, "the deletion is not sent again");
    assert!(settle(&mut app).await, "the list is read again");
    assert_eq!(
        view(&mut app, (80, 24))[1..3],
        ["1 item", "▸ [decision]    unverified, 9d left  seedling"],
        "the daemon did not delete it, and the list shows it"
    );
    assert_eq!(list_requests(&stub).len(), 3);
}

#[tokio::test]
async fn a_superseded_or_deleted_item_says_why_it_cannot_be_corrected_and_sends_nothing() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'h').await;
    assert!(settle(&mut app).await);

    for _ in 0..3 {
        press_char(&mut app, 'j').await;
    }
    press_char(&mut app, 'c').await;
    assert_eq!(
        last_notice(&app),
        "Memory 4444dddd is superseded and cannot be corrected: correct the item that replaced it"
    );
    press_char(&mut app, 'j').await;
    press_char(&mut app, 'c').await;
    assert_eq!(
        last_notice(&app),
        "Memory 5555eeee is deleted and cannot be corrected: its text is erased"
    );
    press_char(&mut app, 'd').await;
    assert_eq!(
        last_notice(&app),
        "Memory 5555eeee is already deleted: its text is erased"
    );
    assert!(matches!(
        &app.overlay,
        OverlayState::SeedMemory(inspector)
            if inspector.correcting.is_none() && inspector.deleting.is_none()
    ));
    assert_eq!(view(&mut app, (80, 24))[1], "5 items");
    assert_eq!(writes(&stub), Vec::<Value>::new());
    assert_eq!(deletions(&stub), Vec::<Value>::new());
}

#[tokio::test]
async fn neither_key_does_anything_while_the_list_is_read_for_the_first_time() {
    let stub = stub_with(items_now()).await;
    let gate = stub.hold_next_list();
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    lists_seen(&stub, 1).await;
    press_char(&mut app, 'c').await;
    press_char(&mut app, 'd').await;
    assert!(matches!(
        &app.overlay,
        OverlayState::SeedMemory(inspector)
            if inspector.correcting.is_none() && inspector.deleting.is_none()
    ));
    assert_eq!(view(&mut app, (80, 24))[1], "Reading the list…");
    assert_eq!(helpers::notification_texts(&app), Vec::<String>::new());
    gate.notify_one();
    assert!(settle(&mut app).await);
    assert_eq!(view(&mut app, (80, 24))[1], "2 items");
}

const STANDARD_FORM_HINTS: &str = "EDIT  ·  Ctrl-S save  ·  Esc cancel";
const CTRL_C_HINT: &str = "Ctrl-C does not quit seed. Press Esc, then :q (or ZZ) to quit";

/// Sets the editing mode as the daemon's configuration does when it is read
/// or changed.
fn set_editing_mode(app: &mut App, mode: &str) {
    crate::settings::DaemonFeatureEntry::update_from_json(
        &mut app.daemon_features,
        &json!({ "editing_mode": mode }),
    );
}

async fn chord(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    crate::event::step_once(app, KeyEvent::new(code, modifiers)).await;
}

/// An app on a stub that holds the one fact `alpha beta gamma`, in the
/// editing mode `mode`, with the pop-up opened by `:memory` and its list read.
async fn opened_in(mode: &str) -> (MemoryStub, App) {
    let stub = stub_with(vec![item(
        0x1111 << 112,
        SeedMemoryKind::Fact,
        "alpha beta gamma",
    )])
    .await;
    let mut app = app_on(&stub).await;
    set_editing_mode(&mut app, mode);
    open(&mut app).await;
    assert!(settle(&mut app).await);
    (stub, app)
}

/// The text box of the open correction form.
fn form_box(app: &App) -> &crate::input_surface::InputSurface {
    let OverlayState::SeedMemory(inspector) = &app.overlay else {
        panic!("the Memory pop-up is open");
    };
    super::correction_surface(inspector).expect("the correction form is open")
}

fn form_cursor(app: &App) -> (usize, usize) {
    use rsi_tui_base::textarea_cursor::CursorPos;
    form_box(app).textarea.cursor_pos()
}

fn form_selection(app: &App) -> Option<String> {
    crate::input_surface::selected_text(form_box(app))
}

/// Where the pop-up's box is drawn: the row and column of its top left
/// corner, then of its bottom right corner.
fn corners(app: &mut App, size: (u16, u16)) -> [(usize, usize); 2] {
    let rows = screen(app, size);
    let title: Vec<char> = "┌ Memory ".chars().collect();
    let (top, left) = rows
        .iter()
        .enumerate()
        .find_map(|(y, row)| {
            row.windows(title.len())
                .position(|cells| cells == title.as_slice())
                .map(|x| (y, x))
        })
        .expect("the pop-up is drawn");
    let right = rows[top]
        .iter()
        .rposition(|cell| *cell == '┐')
        .expect("the pop-up's top right corner");
    let bottom = (top + 1..rows.len())
        .find(|y| rows[*y][left] == '└')
        .expect("the pop-up's bottom left corner");
    assert_eq!(rows[bottom][right], '┘', "the pop-up's bottom right corner");
    [(top, left), (bottom, right)]
}

/// How far the operator has moved and resized the Memory pop-up: columns,
/// rows, width, height. `None` when it stands where it is drawn by default.
fn moved_by(app: &App) -> Option<(i16, i16, i16, i16)> {
    app.modal_geometries
        .get("SeedMemory")
        .map(|moved| (moved.dx, moved.dy, moved.dw, moved.dh))
}

#[tokio::test]
async fn standard_ctrl_arrows_move_by_a_word_in_the_form_from_its_first_key_and_move_no_pop_up() {
    let (_stub, mut app) = opened_in("standard").await;
    press_char(&mut app, 'c').await;
    dismiss_the_notices(&mut app);
    let form = view(&mut app, (80, 24));
    assert_eq!(form[4], "alpha beta gamma");
    assert_eq!(form[19], STANDARD_FORM_HINTS);
    let stood = corners(&mut app, (80, 24));
    assert_eq!(form_cursor(&app), (0, 16), "the form opens at the end");

    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(
        form_cursor(&app),
        (0, 11),
        "the first key after opening: one word back"
    );
    assert_eq!(corners(&mut app, (80, 24)), stood);
    assert_eq!(moved_by(&app), None);

    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(form_cursor(&app), (0, 6));
    chord(&mut app, KeyCode::Right, KeyModifiers::CONTROL).await;
    assert_eq!(form_cursor(&app), (0, 11), "one word forward");
    press_char(&mut app, 'X').await;
    let form = view(&mut app, (80, 24));
    assert_eq!(form[0], "Correct 11110000  ·  [fact]  ·  personal");
    assert_eq!(form[4], "alpha beta Xgamma", "typed where the cursor went");
    assert_eq!(form[19], STANDARD_FORM_HINTS);
    assert_eq!(corners(&mut app, (80, 24)), stood);
    assert_eq!(moved_by(&app), None);
    assert_eq!(helpers::notification_texts(&app), Vec::<String>::new());
}

#[tokio::test]
async fn standard_ctrl_c_copies_the_forms_selection_and_shows_the_exit_hint_only_with_none() {
    let (stub, mut app) = opened_in("standard").await;
    press_char(&mut app, 'c').await;
    dismiss_the_notices(&mut app);
    let stood = corners(&mut app, (80, 24));

    chord(
        &mut app,
        KeyCode::Left,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    )
    .await;
    assert_eq!(
        form_selection(&app).as_deref(),
        Some("gamma"),
        "the first key after opening: Ctrl-Shift-Left selects one word back"
    );
    chord(&mut app, KeyCode::Left, KeyModifiers::SHIFT).await;
    assert_eq!(form_selection(&app).as_deref(), Some(" gamma"));
    assert_eq!(corners(&mut app, (80, 24)), stood);
    assert_eq!(moved_by(&app), None);

    ctrl(&mut app, 'c').await;
    assert_eq!(form_box(&app).textarea.yank_text(), " gamma", "copied");
    assert_eq!(
        helpers::notification_texts(&app),
        Vec::<String>::new(),
        "a copy raises no notice"
    );
    assert_eq!(
        form_selection(&app).as_deref(),
        Some(" gamma"),
        "a copy keeps the selection"
    );
    assert_eq!(view(&mut app, (80, 24))[4], "alpha beta gamma");

    chord(&mut app, KeyCode::Right, KeyModifiers::NONE).await;
    assert_eq!(form_selection(&app), None);
    ctrl(&mut app, 'c').await;
    assert_eq!(last_notice(&app), CTRL_C_HINT);
    let form = view(&mut app, (80, 24));
    assert_eq!(form[4], "alpha beta gamma");
    assert_eq!(form[19], STANDARD_FORM_HINTS, "the form is still open");
    assert_eq!(writes(&stub), Vec::<Value>::new());
}

#[tokio::test]
async fn in_standard_mode_ctrl_c_as_the_first_key_in_the_form_shows_the_exit_hint() {
    let (_stub, mut app) = opened_in("standard").await;
    press_char(&mut app, 'c').await;
    ctrl(&mut app, 'c').await;
    assert_eq!(last_notice(&app), CTRL_C_HINT);
    let form = view(&mut app, (80, 24));
    assert_eq!(form[4], "alpha beta gamma");
    assert_eq!(form[19], STANDARD_FORM_HINTS);
}

#[tokio::test]
async fn a_change_to_standard_mode_reaches_the_open_form_before_its_next_key() {
    let (_stub, mut app) = opened_in("vim").await;
    press_char(&mut app, 'c').await;
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(
        view(&mut app, (80, 24))[19],
        "NORMAL  ·  Ctrl-S save  ·  Esc cancel"
    );
    let stood = corners(&mut app, (80, 24));

    set_editing_mode(&mut app, "standard");
    assert_eq!(
        view(&mut app, (80, 24))[19],
        STANDARD_FORM_HINTS,
        "the next frame, before any key"
    );
    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(form_cursor(&app), (0, 11));
    press_char(&mut app, 'X').await;
    assert_eq!(view(&mut app, (80, 24))[4], "alpha beta Xgamma");
    assert_eq!(corners(&mut app, (80, 24)), stood);
    assert_eq!(moved_by(&app), None);

    set_editing_mode(&mut app, "vim");
    assert_eq!(
        view(&mut app, (80, 24))[19],
        FORM_HINTS,
        "and back to Vim the same way"
    );
}

#[tokio::test]
async fn in_vim_mode_ctrl_left_still_moves_the_pop_up_and_ctrl_c_still_shows_the_exit_hint() {
    let (_stub, mut app) = opened_in("vim").await;
    press_char(&mut app, 'c').await;
    assert_eq!(view(&mut app, (80, 24))[19], FORM_HINTS);

    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(form_cursor(&app), (0, 16), "the cursor stays");
    assert_eq!(moved_by(&app), Some((-2, 0, 0, 0)), "two columns left");
    chord(&mut app, KeyCode::Right, KeyModifiers::CONTROL).await;
    assert_eq!(moved_by(&app), Some((0, 0, 0, 0)), "and back");

    press(&mut app, KeyCode::Esc).await;
    type_text(&mut app, "vb").await;
    assert_eq!(
        view(&mut app, (80, 24))[19],
        "VISUAL  ·  Ctrl-S save  ·  Esc cancel"
    );
    ctrl(&mut app, 'c').await;
    assert_eq!(last_notice(&app), CTRL_C_HINT);
    let form = view(&mut app, (80, 24));
    assert_eq!(form[4], "alpha beta gamma");
    assert_eq!(form[19], "VISUAL  ·  Ctrl-S save  ·  Esc cancel");
}

#[tokio::test]
async fn standard_ctrl_left_and_ctrl_c_are_as_they_were_at_the_list_and_at_the_delete_question() {
    let (_stub, mut app) = opened_in("standard").await;
    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(
        moved_by(&app),
        Some((-2, 0, 0, 0)),
        "at the list Ctrl-Left moves the pop-up"
    );
    ctrl(&mut app, 'c').await;
    assert_eq!(last_notice(&app), CTRL_C_HINT);

    dismiss_the_notices(&mut app);
    press_char(&mut app, 'd').await;
    assert_eq!(question(&mut app, (80, 24))[5], "▸ No      Yes");
    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(
        moved_by(&app),
        Some((-4, 0, 0, 0)),
        "at the question Ctrl-Left moves the pop-up"
    );
    ctrl(&mut app, 'c').await;
    assert_eq!(last_notice(&app), CTRL_C_HINT);
    assert_eq!(
        question(&mut app, (80, 24))[5],
        "▸ No      Yes",
        "the question is still asked, with the focus where it was"
    );
}

const NOTE_TITLE: &str = "New note: Ctrl-S saves it as an item of yours, verified";
const NOTE_HINTS: &str = "INSERT  ·  Tab next row  ·  Ctrl-S save  ·  Esc cancel";
const STANDARD_NOTE_HINTS: &str = "EDIT  ·  Tab next row  ·  Ctrl-S save  ·  Esc cancel";
const CHOICE_HINTS: &str = "Left/Right change  ·  Tab next row  ·  Ctrl-S save  ·  Esc cancel";
const LIST_HEAD: &str = "Scope [all]  ·  Kind [all]  ·  History [off]";
const NEW_ID: &str = "c0de0001-0000-0000-0000-000000000000";
const NOTE_NOT_CONFIRMED: &str = "Memory note not confirmed by the daemon \
     (Connection closed by daemon); reading the list again";

/// What the daemon says of a personal note that speaks of a project.
const PERSONAL_REFUSAL_DETAIL: &str = "personal memory names a registered project, basename, or git remote token; store project-specific knowledge in a project scope instead";

fn notes(stub: &MemoryStub) -> Vec<Value> {
    stub.params_of("SeedMemoryNote")
}

/// The request of a personal note of `kind` with `text`, as the stub saw it.
fn personal_note(kind: &str, text: &str) -> Value {
    json!({
        "scope": {"kind": "personal"},
        "kind": kind,
        "text": text,
        "claim_operator_direct": true,
    })
}

fn inspector(app: &App) -> &crate::types::SeedMemoryInspector {
    let OverlayState::SeedMemory(inspector) = &app.overlay else {
        panic!("the Memory pop-up is open");
    };
    inspector
}

/// The open new-note form.
fn note_form(app: &App) -> &crate::types::SeedMemoryNoteForm {
    inspector(app)
        .noting
        .as_ref()
        .expect("the new-note form is open")
}

/// Where the cursor of the new-note form's text box is, while the focus is
/// on the text.
fn note_cursor(app: &App) -> (usize, usize) {
    use rsi_tui_base::textarea_cursor::CursorPos;
    super::note_surface(inspector(app))
        .expect("the focus is on the text of the new-note form")
        .textarea
        .cursor_pos()
}

/// The id of the selected item of the list.
fn selected_id(app: &App) -> String {
    let inspector = inspector(app);
    inspector.items[inspector.selected].id.to_string()
}

/// An app that stands in the project `seedling`, on a stub that knows it,
/// with the pop-up open and its first list read.
async fn opened_in_the_project(stub: &MemoryStub) -> App {
    stub.set_projects(&[(PROJECT, "seedling")]);
    let mut app = app_on(stub).await;
    stand_in_the_project(&mut app);
    open(&mut app).await;
    assert!(settle(&mut app).await);
    app
}

#[tokio::test]
async fn a_opens_the_new_note_form_before_the_first_list_is_read_and_on_an_empty_list() {
    let stub = stub_with(Vec::new()).await;
    let mut app = app_on(&stub).await;
    open(&mut app).await;
    assert_eq!(view(&mut app, (80, 24))[1], "Reading the list…");
    press_char(&mut app, 'a').await;
    let form = view(&mut app, (80, 24));
    assert_eq!(
        form[..5],
        [
            NOTE_TITLE,
            "  Scope  [personal]  (no current project: personal only)",
            "  Kind   [fact]  decision   obligation",
            "▸ Text",
            "",
        ]
    );
    assert!(form[5..19].iter().all(String::is_empty), "{form:?}");
    assert_eq!(form[19], NOTE_HINTS);
    assert_eq!(form.len(), 20);

    press(&mut app, KeyCode::Esc).await;
    press(&mut app, KeyCode::Esc).await;
    assert!(inspector(&app).noting.is_none());
    assert!(settle(&mut app).await);
    assert_eq!(view(&mut app, (80, 24))[1], "0 items");

    press_char(&mut app, 'a').await;
    assert_eq!(view(&mut app, (80, 24))[0], NOTE_TITLE);
    assert!(inspector(&app).correcting.is_none() && inspector(&app).deleting.is_none());
    assert_eq!(notes(&stub), Vec::<Value>::new());
    assert_eq!(list_requests(&stub).len(), 1);
}

#[tokio::test]
async fn the_new_note_starts_on_the_lists_project_scope_and_on_its_kind_filter() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_in_the_project(&stub).await;
    for key in ['s', 's', 't', 't'] {
        press_char(&mut app, key).await;
        assert!(settle(&mut app).await);
    }
    assert_eq!(
        view(&mut app, (80, 24))[0],
        "Scope [project: seedling]  ·  Kind [decision]  ·  History [off]"
    );
    press_char(&mut app, 'a').await;
    assert_eq!(
        view(&mut app, (80, 24))[1..4],
        [
            "  Scope   personal  [seedling]",
            "  Kind    fact  [decision]  obligation",
            "▸ Text",
        ]
    );

    press(&mut app, KeyCode::Esc).await;
    press(&mut app, KeyCode::Esc).await;
    for key in ['s', 't', 't'] {
        press_char(&mut app, key).await;
        assert!(settle(&mut app).await);
    }
    assert_eq!(view(&mut app, (80, 24))[0], LIST_HEAD);
    press_char(&mut app, 'a').await;
    assert_eq!(
        view(&mut app, (80, 24))[1..3],
        [
            "  Scope  [personal]  seedling",
            "  Kind   [fact]  decision   obligation",
        ]
    );
    assert_eq!(notes(&stub), Vec::<Value>::new());
}

#[tokio::test]
async fn in_vim_mode_tab_moves_the_focus_left_and_right_choose_and_the_lists_keys_are_letters() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_in_the_project(&stub).await;
    press_char(&mut app, 'a').await;
    type_text(&mut app, "acdqsthjk").await;
    let form = view(&mut app, (80, 24));
    assert_eq!(
        form[..5],
        [
            NOTE_TITLE,
            "  Scope  [personal]  seedling",
            "  Kind   [fact]  decision   obligation",
            "▸ Text",
            "acdqsthjk",
        ]
    );
    assert_eq!(form[19], NOTE_HINTS);
    assert_eq!(list_requests(&stub).len(), 1, "no key reached the list");
    assert!(inspector(&app).correcting.is_none() && inspector(&app).deleting.is_none());

    press(&mut app, KeyCode::Tab).await;
    type_text(&mut app, "xq").await;
    let form = view(&mut app, (80, 24));
    assert_eq!(
        form[1..5],
        [
            "▸ Scope  [personal]  seedling",
            "  Kind   [fact]  decision   obligation",
            "  Text",
            "acdqsthjk",
        ],
        "on the Scope row no key types into the text"
    );
    assert_eq!(form[19], CHOICE_HINTS);
    press(&mut app, KeyCode::Right).await;
    assert_eq!(
        view(&mut app, (80, 24))[1],
        "▸ Scope   personal  [seedling]"
    );
    press(&mut app, KeyCode::Left).await;
    assert_eq!(view(&mut app, (80, 24))[1], "▸ Scope  [personal]  seedling");

    press(&mut app, KeyCode::Tab).await;
    assert_eq!(
        view(&mut app, (80, 24))[2],
        "▸ Kind   [fact]  decision   obligation"
    );
    press(&mut app, KeyCode::Right).await;
    assert_eq!(
        view(&mut app, (80, 24))[2],
        "▸ Kind    fact  [decision]  obligation"
    );
    press(&mut app, KeyCode::Right).await;
    assert_eq!(
        view(&mut app, (80, 24))[2],
        "▸ Kind    fact   decision  [obligation]"
    );
    press(&mut app, KeyCode::Right).await;
    assert_eq!(
        view(&mut app, (80, 24))[2],
        "▸ Kind   [fact]  decision   obligation"
    );
    press(&mut app, KeyCode::Left).await;
    press_char(&mut app, 'j').await;
    let form = view(&mut app, (80, 24));
    assert_eq!(form[2], "▸ Kind    fact   decision  [obligation]");
    assert_eq!(form[4], "acdqsthjk");

    press(&mut app, KeyCode::Tab).await;
    press_char(&mut app, '!').await;
    let form = view(&mut app, (80, 24));
    assert_eq!(form[3..5], ["▸ Text", "acdqsthjk!"]);
    assert_eq!(form[19], NOTE_HINTS, "the text box kept its mode");

    press(&mut app, KeyCode::BackTab).await;
    assert!(view(&mut app, (80, 24))[2].starts_with("▸ Kind"));
    press(&mut app, KeyCode::BackTab).await;
    assert!(view(&mut app, (80, 24))[1].starts_with("▸ Scope"));
    press(&mut app, KeyCode::BackTab).await;
    assert_eq!(view(&mut app, (80, 24))[3], "▸ Text");

    press(&mut app, KeyCode::Esc).await;
    assert_eq!(
        view(&mut app, (80, 24))[19],
        "NORMAL  ·  Tab next row  ·  Ctrl-S save  ·  Esc cancel",
        "Esc leaves insert mode first"
    );
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(view(&mut app, (80, 24))[0], LIST_HEAD);

    press_char(&mut app, 'a').await;
    press(&mut app, KeyCode::Tab).await;
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(
        view(&mut app, (80, 24))[0],
        LIST_HEAD,
        "Esc on a choice row cancels at once"
    );
    assert_eq!(notes(&stub), Vec::<Value>::new());
    assert_eq!(list_requests(&stub).len(), 1);
}

#[tokio::test]
async fn in_standard_mode_the_new_notes_keys_move_choose_and_type_and_esc_cancels() {
    let (stub, mut app) = opened_in("standard").await;
    press_char(&mut app, 'a').await;
    type_text(&mut app, "acdqsthjk").await;
    let form = view(&mut app, (80, 24));
    assert_eq!(
        form[1..5],
        [
            "  Scope  [personal]  (no current project: personal only)",
            "  Kind   [fact]  decision   obligation",
            "▸ Text",
            "acdqsthjk",
        ]
    );
    assert_eq!(form[19], STANDARD_NOTE_HINTS);

    press(&mut app, KeyCode::Tab).await;
    press(&mut app, KeyCode::Right).await;
    press(&mut app, KeyCode::Left).await;
    let form = view(&mut app, (80, 24));
    assert_eq!(
        form[1], "▸ Scope  [personal]  (no current project: personal only)",
        "with no project the scope has one choice"
    );
    assert_eq!(form[19], CHOICE_HINTS);

    press(&mut app, KeyCode::Tab).await;
    press(&mut app, KeyCode::Right).await;
    press_char(&mut app, 'z').await;
    let form = view(&mut app, (80, 24));
    assert_eq!(form[2], "▸ Kind    fact  [decision]  obligation");
    assert_eq!(form[4], "acdqsthjk");

    press(&mut app, KeyCode::Tab).await;
    press_char(&mut app, '!').await;
    assert_eq!(view(&mut app, (80, 24))[3..5], ["▸ Text", "acdqsthjk!"]);
    press(&mut app, KeyCode::BackTab).await;
    assert!(view(&mut app, (80, 24))[2].starts_with("▸ Kind"));
    press(&mut app, KeyCode::Tab).await;

    press(&mut app, KeyCode::Esc).await;
    assert_eq!(view(&mut app, (80, 24))[0], LIST_HEAD);
    assert_eq!(notes(&stub), Vec::<Value>::new());
    assert_eq!(list_requests(&stub).len(), 1);
}

#[tokio::test]
async fn standard_ctrl_arrows_move_by_a_word_in_the_new_note_and_move_the_pop_up_off_its_text() {
    let (_stub, mut app) = opened_in("standard").await;
    press_char(&mut app, 'a').await;
    dismiss_the_notices(&mut app);
    let stood = corners(&mut app, (80, 24));
    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(
        moved_by(&app),
        None,
        "the first key after opening goes to the text box"
    );

    type_text(&mut app, "alpha beta gamma").await;
    assert_eq!(note_cursor(&app), (0, 16));
    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(note_cursor(&app), (0, 11), "one word back");
    press_char(&mut app, 'X').await;
    let form = view(&mut app, (80, 24));
    assert_eq!(form[4], "alpha beta Xgamma", "typed where the cursor went");
    assert_eq!(form[19], STANDARD_NOTE_HINTS);
    assert_eq!(corners(&mut app, (80, 24)), stood);
    assert_eq!(moved_by(&app), None);
    assert_eq!(helpers::notification_texts(&app), Vec::<String>::new());

    press(&mut app, KeyCode::Tab).await;
    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(
        moved_by(&app),
        Some((-2, 0, 0, 0)),
        "on the Scope row no text box is claimed: Ctrl-Left moves the pop-up"
    );
    assert_eq!(note_form(&app).text, "alpha beta Xgamma");
}

#[tokio::test]
async fn in_standard_mode_ctrl_c_as_the_first_key_in_the_new_note_shows_the_exit_hint() {
    let (stub, mut app) = opened_in("standard").await;
    press_char(&mut app, 'a').await;
    ctrl(&mut app, 'c').await;
    assert_eq!(last_notice(&app), CTRL_C_HINT);
    let form = view(&mut app, (80, 24));
    assert_eq!(form[0], NOTE_TITLE);
    assert_eq!(form[19], STANDARD_NOTE_HINTS);
    assert_eq!(notes(&stub), Vec::<Value>::new());
}

#[tokio::test]
async fn a_change_to_standard_mode_reaches_the_open_new_note_before_its_next_key() {
    let (_stub, mut app) = opened_in("vim").await;
    press_char(&mut app, 'a').await;
    type_text(&mut app, "alpha beta gamma").await;
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(
        view(&mut app, (80, 24))[19],
        "NORMAL  ·  Tab next row  ·  Ctrl-S save  ·  Esc cancel"
    );
    let stood = corners(&mut app, (80, 24));

    set_editing_mode(&mut app, "standard");
    assert_eq!(
        view(&mut app, (80, 24))[19],
        STANDARD_NOTE_HINTS,
        "the next frame, before any key"
    );
    chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
    assert_eq!(note_cursor(&app), (0, 11));
    press_char(&mut app, 'X').await;
    assert_eq!(view(&mut app, (80, 24))[4], "alpha beta Xgamma");
    assert_eq!(corners(&mut app, (80, 24)), stood);
    assert_eq!(moved_by(&app), None);

    set_editing_mode(&mut app, "vim");
    assert_eq!(
        view(&mut app, (80, 24))[19],
        NOTE_HINTS,
        "and back to Vim the same way"
    );
}

/// The open command line of the new note's text box: what it holds, with its
/// first character, and where its cursor is. `None` when no line is open or
/// the focus is off the text.
fn note_command_line(app: &App) -> Option<(String, usize)> {
    super::note_surface(inspector(app))?
        .vim_state
        .cmdline
        .as_ref()
        .map(|line| (line.prompt(), line.cursor))
}

#[tokio::test]
async fn in_vim_mode_tab_stays_in_the_new_notes_open_command_line_and_moves_the_focus_once_it_is_closed()
 {
    use crate::types::SeedMemoryNoteRow;
    crate::vim_textarea::reset_search_state();
    let normal = "NORMAL  ·  Tab next row  ·  Ctrl-S save  ·  Esc cancel";
    let (stub, mut app) = opened_in("vim").await;
    press_char(&mut app, 'a').await;
    type_text(&mut app, "alpha beta").await;
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(view(&mut app, (80, 24))[19], normal);
    assert_eq!(note_command_line(&app), None);

    for (opener, typed) in [(':', "noh"), ('/', "be")] {
        press_char(&mut app, opener).await;
        type_text(&mut app, typed).await;
        let line = Some((format!("{opener}{typed}"), typed.len()));
        assert_eq!(note_command_line(&app), line, "the line is open");

        press(&mut app, KeyCode::Tab).await;
        assert_eq!(note_form(&app).focus, SeedMemoryNoteRow::Text);
        assert_eq!(
            note_command_line(&app),
            line,
            "Tab leaves the line open and types nothing into it"
        );
        press(&mut app, KeyCode::BackTab).await;
        chord(&mut app, KeyCode::Tab, KeyModifiers::SHIFT).await;
        assert_eq!(note_form(&app).focus, SeedMemoryNoteRow::Text);
        assert_eq!(note_command_line(&app), line, "and so does Shift-Tab");
        assert_eq!(
            view(&mut app, (80, 24))[3..5],
            ["▸ Text", "alpha beta"],
            "the mark stays on the Text row"
        );

        press(&mut app, KeyCode::Esc).await;
        assert_eq!(note_command_line(&app), None, "Esc closes the line");
        assert_eq!(
            note_form(&app).focus,
            SeedMemoryNoteRow::Text,
            "and the form stays open on its text"
        );
        assert_eq!(note_form(&app).text, "alpha beta");
        let form = view(&mut app, (80, 24));
        assert_eq!(form[0], NOTE_TITLE);
        assert_eq!(form[3..5], ["▸ Text", "alpha beta"]);
        assert_eq!(form[19], normal);
    }

    press(&mut app, KeyCode::Tab).await;
    assert_eq!(
        note_form(&app).focus,
        SeedMemoryNoteRow::Scope,
        "with the line closed Tab moves the focus"
    );
    assert!(view(&mut app, (80, 24))[1].starts_with("▸ Scope"));
    press(&mut app, KeyCode::BackTab).await;
    assert_eq!(note_form(&app).focus, SeedMemoryNoteRow::Text);
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(
        view(&mut app, (80, 24))[0],
        LIST_HEAD,
        "at rest in normal mode Esc cancels the form"
    );
    assert_eq!(notes(&stub), Vec::<Value>::new());
    assert_eq!(list_requests(&stub).len(), 1);
}

#[tokio::test]
async fn a_new_note_typed_and_saved_through_the_overlay_key_handler_is_sent_once_and_selected() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_on(&stub).await;
    let mut keys = vec![KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)];
    keys.extend(
        "The hub builds."
            .chars()
            .map(|key| KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)),
    );
    keys.push(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    for key in keys {
        assert!(
            crate::overlay::handle_overlay_key(&mut app, key).await,
            "the pop-up takes {key:?}"
        );
    }
    assert_eq!(
        notes(&stub),
        [personal_note("fact", "The hub builds.")],
        "the scope, the kind, the text and the operator's claim, and no other field"
    );
    assert_eq!(last_notice(&app), "Memory noted: c0de0001");
    assert!(inspector(&app).noting.is_none(), "the form closed");

    assert!(settle(&mut app).await, "the list is read again");
    assert_eq!(selected_id(&app), NEW_ID);
    let rows = view(&mut app, (80, 24));
    assert_eq!(
        rows[..4],
        [
            LIST_HEAD,
            "3 items",
            "▸ [fact]        verified             personal",
            "    The hub builds.",
        ]
    );
    assert!(rows.contains(&format!("id: {NEW_ID}")), "{rows:?}");
    assert_eq!(notes(&stub).len(), 1);
    assert_eq!(
        list_requests(&stub),
        [request(None, None, false), request(None, None, false)]
    );
    assert_eq!(
        stub.items()[0].verified_how.as_deref(),
        Some("operator_direct")
    );
}

#[tokio::test]
async fn a_saved_note_the_lists_filters_would_leave_out_sets_them_to_all_and_says_so() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_in_the_project(&stub).await;
    for key in ['s', 't', 'h'] {
        press_char(&mut app, key).await;
        assert!(settle(&mut app).await);
    }
    assert_eq!(
        view(&mut app, (80, 24))[0],
        "Scope [personal]  ·  Kind [fact]  ·  History [on]"
    );
    press_char(&mut app, 'a').await;
    press(&mut app, KeyCode::Tab).await;
    press(&mut app, KeyCode::Right).await;
    press(&mut app, KeyCode::Tab).await;
    press(&mut app, KeyCode::Right).await;
    press(&mut app, KeyCode::Tab).await;
    type_text(&mut app, "Ship first").await;
    ctrl(&mut app, 's').await;
    assert_eq!(
        notes(&stub),
        [json!({
            "scope": {"kind": "project", "project_id": PROJECT},
            "kind": "decision",
            "text": "Ship first",
            "claim_operator_direct": true,
        })]
    );
    assert_eq!(
        last_notice(&app),
        "Memory noted: c0de0001; the scope and kind filters are now all, to show it"
    );
    assert!(settle(&mut app).await);
    assert_eq!(selected_id(&app), NEW_ID);
    assert_eq!(
        view(&mut app, (80, 24))[0],
        "Scope [all]  ·  Kind [all]  ·  History [on]",
        "the history filter is not touched"
    );
    assert_eq!(
        list_requests(&stub).last(),
        Some(&request(None, None, true))
    );
}

#[test]
fn only_a_filter_that_would_leave_the_note_out_goes_to_all() {
    use crate::types::{SeedMemoryInspector, SeedMemoryScopeFilter as Scope};
    let other = uuid::Uuid::from_u128(0xFEED);
    let with = |scope: Scope, kind: Option<SeedMemoryKind>| SeedMemoryInspector {
        scope,
        kind,
        history: true,
        project: Some((PROJECT, "seedling".to_string())),
        ..SeedMemoryInspector::default()
    };
    let fact = SeedMemoryKind::Fact;
    let cases = [
        (Scope::All, None, None, (false, false)),
        (Scope::Personal, Some(fact), None, (false, false)),
        (Scope::Project, Some(fact), Some(PROJECT), (false, false)),
        (Scope::Personal, None, Some(PROJECT), (true, false)),
        (Scope::Project, None, None, (true, false)),
        (Scope::Project, None, Some(other), (true, false)),
        (
            Scope::All,
            Some(SeedMemoryKind::Decision),
            None,
            (false, true),
        ),
        (
            Scope::Project,
            Some(SeedMemoryKind::Obligation),
            None,
            (true, true),
        ),
    ];
    for (scope, kind, project, widened) in cases {
        let mut inspector = with(scope, kind);
        assert_eq!(
            super::widen_the_filters(&mut inspector, project, fact),
            widened,
            "{scope:?} {kind:?} {project:?}"
        );
        let scope_after = if widened.0 { Scope::All } else { scope };
        let kind_after = if widened.1 { None } else { kind };
        assert_eq!((inspector.scope, inspector.kind), (scope_after, kind_after));
        assert!(inspector.history);
    }
    assert_eq!(super::widened_in_words((false, false)), "");
    assert_eq!(
        super::widened_in_words((true, false)),
        "; the scope filter is now all, to show it"
    );
    assert_eq!(
        super::widened_in_words((false, true)),
        "; the kind filter is now all, to show it"
    );
}

#[tokio::test]
async fn a_blank_new_note_and_one_over_the_bound_are_not_sent_and_say_why() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'a').await;
    ctrl(&mut app, 's').await;
    assert_eq!(
        view(&mut app, (80, 24))[18],
        "Not sent: memory text must not be blank."
    );
    type_text(&mut app, "  ").await;
    ctrl(&mut app, 's').await;
    assert_eq!(
        note_form(&app).notice.as_deref(),
        Some("Not sent: memory text must not be blank.")
    );

    assert!(crate::overlay::try_paste_text_overlay(
        &mut app,
        &"x".repeat(4097)
    ));
    ctrl(&mut app, 's').await;
    let over = view(&mut app, (80, 24));
    assert_eq!(over[0], NOTE_TITLE);
    assert_eq!(over[18], "Not sent: memory text exceeds 4096 UTF-8 bytes.");
    assert_eq!(notes(&stub), Vec::<Value>::new());
    assert_eq!(list_requests(&stub).len(), 1);
}

#[tokio::test]
async fn a_paste_goes_into_the_new_notes_text_from_a_choice_row_and_the_focus_follows() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_in_the_project(&stub).await;
    press_char(&mut app, 'a').await;
    press(&mut app, KeyCode::Tab).await;
    assert!(crate::overlay::try_paste_text_overlay(
        &mut app,
        "The hub builds."
    ));
    let form = view(&mut app, (80, 24));
    assert_eq!(form[1], "  Scope  [personal]  seedling");
    assert_eq!(form[3..5], ["▸ Text", "The hub builds."]);
    ctrl(&mut app, 's').await;
    assert_eq!(notes(&stub), [personal_note("fact", "The hub builds.")]);
}

#[tokio::test]
async fn a_refused_new_note_keeps_the_form_and_names_the_scope_row_after_the_personal_refusal() {
    let stub = stub_with(items_now()).await;
    stub.script(&[
        Write::Refused(
            "personal_memory_contains_project_content",
            PERSONAL_REFUSAL_DETAIL,
        ),
        Write::Refused(
            "memory_author_conflict",
            "claim_operator_direct requires operator authentication",
        ),
    ]);
    let mut app = opened_in_the_project(&stub).await;
    press_char(&mut app, 'a').await;
    type_text(&mut app, "seedling ships").await;
    ctrl(&mut app, 's').await;
    let refused = view(&mut app, (80, 24));
    assert_eq!(refused[0], NOTE_TITLE);
    assert_eq!(refused[3..5], ["▸ Text", "seedling ships"]);
    assert_eq!(
        refused[15..19],
        [
            "personal_memory_contains_project_content: personal memory names a",
            "registered project, basename, or git remote token; store",
            "project-specific knowledge in a project scope instead",
            "The Scope row keeps the note with the project seedling.",
        ]
    );
    assert_eq!(notes(&stub).len(), 1, "nothing is sent again by itself");
    assert_eq!(list_requests(&stub).len(), 1, "a refusal reads no list");

    press(&mut app, KeyCode::Tab).await;
    press(&mut app, KeyCode::Right).await;
    ctrl(&mut app, 's').await;
    assert_eq!(
        note_form(&app).notice.as_deref(),
        Some("memory_author_conflict: claim_operator_direct requires operator authentication"),
        "another refusal is the daemon's code and words alone"
    );
    assert_eq!(note_form(&app).text, "seedling ships");
    assert_eq!(
        notes(&stub)[1]["scope"],
        json!({"kind": "project", "project_id": PROJECT}),
        "Ctrl-S saves from the Scope row, with the scope the operator chose"
    );
    assert_eq!(stub.items().len(), 5, "no item was written");
}

#[tokio::test]
async fn without_a_project_the_personal_refusal_is_the_daemons_code_and_words_alone() {
    let stub = stub_with(items_now()).await;
    stub.script(&[Write::Refused(
        "personal_memory_contains_project_content",
        PERSONAL_REFUSAL_DETAIL,
    )]);
    let mut app = opened_on(&stub).await;
    press_char(&mut app, 'a').await;
    type_text(&mut app, "seedling ships").await;
    ctrl(&mut app, 's').await;
    assert_eq!(
        note_form(&app).notice,
        Some(format!(
            "personal_memory_contains_project_content: {PERSONAL_REFUSAL_DETAIL}"
        ))
    );
    assert_eq!(notes(&stub).len(), 1);
}

#[tokio::test]
async fn a_new_note_whose_answer_is_lost_is_not_sent_again_and_the_list_settles_it() {
    let stub = stub_with(items_now()).await;
    stub.script(&[Write::StoredThenLost]);
    let mut app = opened_on(&stub).await;
    for key in ['t', 't'] {
        press_char(&mut app, key).await;
        assert!(settle(&mut app).await);
    }
    press_char(&mut app, 'a').await;
    press(&mut app, KeyCode::Tab).await;
    press(&mut app, KeyCode::Tab).await;
    assert_eq!(
        view(&mut app, (80, 24))[2],
        "▸ Kind    fact  [decision]  obligation",
        "the kind starts on the list's kind filter"
    );
    press(&mut app, KeyCode::Left).await;
    press(&mut app, KeyCode::Tab).await;
    type_text(&mut app, "The hub builds.").await;
    ctrl(&mut app, 's').await;
    let said = format!("{NOTE_NOT_CONFIRMED}; the kind filter is now all, to show it");
    assert_eq!(last_notice(&app), said);
    let held = view(&mut app, (80, 24));
    assert_eq!(held[0], NOTE_TITLE);
    assert_eq!(held[4], "The hub builds.");
    assert_eq!(
        held[17..19],
        [
            "Memory note not confirmed by the daemon (Connection closed by daemon);",
            "reading the list again; the kind filter is now all, to show it",
        ]
    );
    assert!(note_form(&app).unconfirmed);

    ctrl(&mut app, 's').await;
    assert_eq!(note_form(&app).notice.as_deref(), Some(super::SAVE_HELD));
    assert_eq!(notes(&stub).len(), 1, "no second write of the same form");
    press_char(&mut app, 'x').await;
    assert_eq!(
        note_form(&app).notice.as_deref(),
        Some(super::NOTE_CHANGE_HELD)
    );
    assert_eq!(view(&mut app, (80, 24))[4], "The hub builds.");
    assert_eq!(note_form(&app).text, "The hub builds.");

    assert!(settle(&mut app).await);
    assert_eq!(
        last_notice(&app),
        "Memory note: the daemon holds the note as c0de0001"
    );
    assert!(inspector(&app).noting.is_none(), "the form closed");
    assert_eq!(selected_id(&app), NEW_ID);
    let rows = view(&mut app, (80, 24));
    assert_eq!(rows[..2], [LIST_HEAD, "3 items"]);
    assert_eq!(notes(&stub), [personal_note("fact", "The hub builds.")]);
    assert_eq!(
        list_requests(&stub),
        [
            request(None, None, false),
            request(None, Some(json!(["fact"])), false),
            request(None, Some(json!(["decision"])), false),
            request(None, None, false),
        ],
        "one list after the lost answer, with filters that show the note"
    );
}

#[tokio::test]
async fn a_lost_new_note_the_daemon_did_not_store_can_be_sent_again_once_a_list_shows_it() {
    let stub = stub_with(items_now()).await;
    let mut app = opened_on(&stub).await;
    stub.script(&[Write::Lost]);
    stub.refuse_lists(1);
    press_char(&mut app, 'a').await;
    type_text(&mut app, "The hub builds.").await;
    ctrl(&mut app, 's').await;
    assert_eq!(last_notice(&app), NOTE_NOT_CONFIRMED);
    assert!(settle(&mut app).await, "the read that failed is shown");
    assert!(
        note_form(&app).unconfirmed,
        "a read that failed settles nothing"
    );
    assert_eq!(note_form(&app).notice.as_deref(), Some(NOTE_NOT_CONFIRMED));

    ctrl(&mut app, 's').await;
    assert_eq!(note_form(&app).notice.as_deref(), Some(super::SAVE_HELD));
    assert_eq!(notes(&stub).len(), 1);
    assert!(settle(&mut app).await, "the held save read the list again");
    assert!(!note_form(&app).unconfirmed);
    assert_eq!(
        note_form(&app).notice.as_deref(),
        Some(super::NOTE_NOT_STORED)
    );
    assert_eq!(note_form(&app).text, "The hub builds.");
    assert_eq!(view(&mut app, (80, 24))[4], "The hub builds.");

    ctrl(&mut app, 's').await;
    assert_eq!(notes(&stub).len(), 2);
    assert_eq!(last_notice(&app), "Memory noted: c0de0001");
    assert!(settle(&mut app).await);
    assert_eq!(selected_id(&app), NEW_ID);
    assert_eq!(view(&mut app, (80, 24))[1], "3 items");
}

#[tokio::test]
async fn a_daemon_that_serves_the_memory_without_the_note_opens_no_form_and_says_so() {
    let stub = stub_with(items_now()).await;
    stub.serve_only(Some(&[
        "GetDaemonCapabilities",
        "ListProjects",
        "SeedMemoryList",
        "SeedMemoryShow",
        "SeedMemoryCorrect",
        "SeedMemoryDelete",
    ]));
    let mut app = app_on(&stub).await;
    app.client
        .get_daemon_capabilities()
        .await
        .expect("capabilities");
    open(&mut app).await;
    assert!(settle(&mut app).await);
    press_char(&mut app, 'a').await;
    assert!(inspector(&app).noting.is_none());
    assert_eq!(
        last_notice(&app),
        "A new note: this daemon does not serve it"
    );
    assert_eq!(view(&mut app, (80, 24))[0], LIST_HEAD);
    assert_eq!(notes(&stub), Vec::<Value>::new());
}

#[tokio::test]
async fn the_help_is_the_new_notes_own_route_while_the_form_is_open() {
    use crate::action_registry::{
        HelpRouting, OverlayHelpClass as C, OverlayHelpRole, overlay_help_route,
        overlay_help_routing,
    };
    let stub = stub_with(items_now()).await;
    let mut app = opened_on(&stub).await;
    assert_eq!(
        overlay_help_routing(&app.overlay),
        HelpRouting::Routed(C::SeedMemory)
    );
    press_char(&mut app, 'a').await;
    assert_eq!(
        overlay_help_routing(&app.overlay),
        HelpRouting::Routed(C::SeedMemoryNote)
    );
    press(&mut app, KeyCode::Tab).await;
    assert_eq!(
        overlay_help_routing(&app.overlay),
        HelpRouting::Routed(C::SeedMemoryNote),
        "on every row"
    );

    assert_eq!(C::SeedMemoryNote.index(), 64);
    assert_eq!(C::ALL.last(), Some(&C::SeedMemoryNote));
    assert_eq!(C::ALL.len(), 65);
    let memory: Vec<(&str, &str)> = overlay_help_route(C::SeedMemory)
        .expect("the Memory route")
        .entries()
        .map(|entry| (entry.keys, entry.label))
        .collect();
    let add = memory
        .iter()
        .position(|row| *row == ("a", "Add a new note: scope, kind and text"))
        .expect("the Memory route has the `a` row");
    assert_eq!(memory[add + 1].0, "c", "right above `c`");

    let note = overlay_help_route(C::SeedMemoryNote).expect("the new-note route");
    assert_eq!(note.title, "Memory / New note");
    let role_of = |keys: &str| {
        note.entries()
            .find(|entry| entry.keys == keys)
            .map(|entry| entry.role)
    };
    assert_eq!(role_of("Tab / Shift-Tab"), Some(OverlayHelpRole::Navigate));
    assert_eq!(role_of("Left / Right"), Some(OverlayHelpRole::Action));
    assert_eq!(role_of("Ctrl-S"), Some(OverlayHelpRole::Action));
    assert!(
        note.entries()
            .any(|entry| entry.keys == "Esc" && entry.role == OverlayHelpRole::Close),
        "the route has a close key"
    );
}

/// A form of the pop-up that has a text box.
#[derive(Clone, Copy, Debug)]
enum TextForm {
    Note,
    Correction,
}

const BOTH_FORMS: [TextForm; 2] = [TextForm::Note, TextForm::Correction];

/// The screens the open command line is drawn on: the pop-up's content is 72
/// cells by 20 rows on the first and 32 cells by 6 rows on the second.
const LINE_SIZES: [(u16, u16); 2] = [(80, 24), (40, 10)];

/// Opens `form` from the list. The new note gets the text `alpha beta`; the
/// correction starts with the item's `alpha beta gamma`.
async fn open_form(app: &mut App, form: TextForm) {
    match form {
        TextForm::Note => {
            press_char(app, 'a').await;
            type_text(app, "alpha beta").await;
        }
        TextForm::Correction => press_char(app, 'c').await,
    }
}

fn form_is_open(app: &App, form: TextForm) -> bool {
    match form {
        TextForm::Note => inspector(app).noting.is_some(),
        TextForm::Correction => inspector(app).correcting.is_some(),
    }
}

/// The text `form` holds.
fn form_text(app: &App, form: TextForm) -> String {
    match form {
        TextForm::Note => note_form(app).text.clone(),
        TextForm::Correction => inspector(app)
            .correcting
            .as_ref()
            .expect("the correction form is open")
            .text
            .clone(),
    }
}

/// The last row the pop-up draws between its borders on a screen of `size`:
/// what it says without the blanks at its end, and which of its cells, counted
/// from its first, are drawn reversed.
fn last_row(app: &mut App, size: (u16, u16)) -> (String, Vec<usize>) {
    use ratatui::style::Modifier;
    let [(_, left), (bottom, right)] = corners(app, size);
    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    let cells: Vec<_> = (left + 2..right - 1)
        .map(|x| &buffer[(x as u16, (bottom - 1) as u16)])
        .collect();
    let text: String = cells.iter().map(|cell| cell.symbol()).collect();
    let reversed = cells
        .iter()
        .enumerate()
        .filter(|(_, cell)| cell.modifier.contains(Modifier::REVERSED))
        .map(|(at, _)| at)
        .collect();
    (text.trim_end().to_string(), reversed)
}

/// With the text box of `form` at rest in normal mode: each of `:`, `/` and
/// `?` opens a line that takes the form's last row, with the cursor's cell
/// reversed, and moves no other row; Esc closes the line and the form is
/// drawn as it was at rest, still open. `?` is the backward search line: the
/// text box of a form has it since #1380 (`VimSurface::Form`).
async fn the_open_line_takes_only_the_last_row(
    app: &mut App,
    form: TextForm,
    size: (u16, u16),
) -> Vec<String> {
    let case = format!("{form:?} on {size:?}");
    let at_rest = view(app, size);
    let last = at_rest.len() - 1;
    assert!(
        at_rest[last].ends_with("Ctrl-S save  ·  Esc cancel"),
        "{case}: {at_rest:?}"
    );
    assert_eq!(
        last_row(app, size),
        (at_rest[last].clone(), Vec::new()),
        "{case}: no cell of the keys is reversed"
    );
    for (opener, typed) in [(':', "noh"), ('/', "be"), ('?', "be")] {
        let line = format!("{opener}{typed}");
        press_char(app, opener).await;
        type_text(app, typed).await;
        let open = view(app, size);
        assert_eq!(open[last], line, "{case}: the last row is the line");
        assert_eq!(open[..last], at_rest[..last], "{case}: no other row moves");
        assert_eq!(
            last_row(app, size),
            (line.clone(), vec![line.len()]),
            "{case}: the cell after the last character is the cursor"
        );
        press(app, KeyCode::Left).await;
        assert_eq!(
            last_row(app, size),
            (line.clone(), vec![line.len() - 1]),
            "{case}: Left moves the cursor onto the last character"
        );

        press(app, KeyCode::Esc).await;
        assert_eq!(
            view(app, size),
            at_rest,
            "{case}: Esc closes the line and the keys are back"
        );
        assert!(form_is_open(app, form), "{case}: the form is still open");
    }
    at_rest
}

#[tokio::test]
async fn in_vim_mode_the_open_command_line_takes_the_last_row_of_both_memory_forms_until_esc_closes_it()
 {
    for (form, size) in BOTH_FORMS
        .into_iter()
        .flat_map(|form| LINE_SIZES.map(|size| (form, size)))
    {
        crate::vim_textarea::reset_search_state();
        let (stub, mut app) = opened_in("vim").await;
        open_form(&mut app, form).await;
        press(&mut app, KeyCode::Esc).await;
        let text = form_text(&app, form);

        let at_rest = the_open_line_takes_only_the_last_row(&mut app, form, size).await;
        let keys = match (form, size) {
            (TextForm::Note, (80, _)) => "NORMAL  ·  Tab next row  ·  Ctrl-S save  ·  Esc cancel",
            (TextForm::Correction, (80, _)) => "NORMAL  ·  Ctrl-S save  ·  Esc cancel",
            _ => "Ctrl-S save  ·  Esc cancel",
        };
        assert_eq!(
            at_rest.last().map(String::as_str),
            Some(keys),
            "{form:?} on {size:?}"
        );
        assert_eq!(
            form_text(&app, form),
            text,
            "no key of a line went into the text"
        );
        assert_eq!(notes(&stub), Vec::<Value>::new());
        assert_eq!(writes(&stub), Vec::<Value>::new());
        assert_eq!(list_requests(&stub).len(), 1);
    }
}

#[tokio::test]
async fn what_the_last_save_said_stays_on_its_rows_while_the_command_line_of_a_memory_form_is_open()
{
    for (form, size) in BOTH_FORMS
        .into_iter()
        .flat_map(|form| LINE_SIZES.map(|size| (form, size)))
    {
        crate::vim_textarea::reset_search_state();
        let (stub, mut app) = opened_in("vim").await;
        stub.script(&[Write::Refused(
            "memory_text_invalid",
            "memory text must not contain NUL bytes",
        )]);
        open_form(&mut app, form).await;
        ctrl(&mut app, 's').await;
        press(&mut app, KeyCode::Esc).await;
        let said = "memory_text_invalid: memory text must not contain NUL bytes";
        assert_eq!(
            view(&mut app, (80, 24))[18],
            said,
            "{form:?}: the row above the keys says what the last save said"
        );

        let at_rest = the_open_line_takes_only_the_last_row(&mut app, form, size).await;
        assert_eq!(
            view(&mut app, (80, 24))[18],
            said,
            "{form:?}: and still does"
        );
        assert_eq!(
            at_rest.len(),
            usize::from(size.1) - 4,
            "{form:?} on {size:?}"
        );
        assert_eq!(notes(&stub).len() + writes(&stub).len(), 1);
    }
}

#[tokio::test]
async fn in_standard_mode_the_keys_that_open_a_line_in_vim_are_typed_into_the_text_of_both_memory_forms()
 {
    for (form, size) in BOTH_FORMS
        .into_iter()
        .flat_map(|form| LINE_SIZES.map(|size| (form, size)))
    {
        let (stub, mut app) = opened_in("standard").await;
        open_form(&mut app, form).await;
        let before = form_text(&app, form);
        let keys = view(&mut app, size)
            .last()
            .cloned()
            .expect("the form has rows");
        let wide_keys = match form {
            TextForm::Note => STANDARD_NOTE_HINTS,
            TextForm::Correction => STANDARD_FORM_HINTS,
        };
        let expected = match size {
            (80, _) => wide_keys,
            _ => "Ctrl-S save  ·  Esc cancel",
        };
        assert_eq!(keys, expected, "{form:?} on {size:?}");

        type_text(&mut app, ":noh/be?be").await;
        assert_eq!(
            form_text(&app, form),
            format!("{before}:noh/be?be"),
            "{form:?}"
        );
        assert_eq!(
            last_row(&mut app, size),
            (keys, Vec::new()),
            "{form:?} on {size:?}: the keys stay on the last row"
        );
        assert!(
            view(&mut app, (80, 24)).contains(&format!("{before}:noh/be?be")),
            "{form:?}: what was typed is drawn in the text"
        );
        assert!(form_is_open(&app, form));
        assert_eq!(notes(&stub), Vec::<Value>::new());
        assert_eq!(writes(&stub), Vec::<Value>::new());
    }
}

#[tokio::test]
async fn a_command_line_longer_than_the_last_row_of_a_memory_form_keeps_its_cursor_on_the_rows_last_cell()
 {
    let size = (40, 10);
    let wide = "東京都港区".repeat(8);
    for form in BOTH_FORMS {
        crate::vim_textarea::reset_search_state();
        let (_stub, mut app) = opened_in("vim").await;
        open_form(&mut app, form).await;
        press(&mut app, KeyCode::Esc).await;
        let at_rest = view(&mut app, size);
        let last = at_rest.len() - 1;
        let stood = corners(&mut app, size);

        press_char(&mut app, ':').await;
        type_text(&mut app, &"x".repeat(40)).await;
        let open = view(&mut app, size);
        assert_eq!(
            open[last],
            format!(":…{}", "x".repeat(29)),
            "{form:?}: the line's first character, the mark, and the 29 cells before the cursor"
        );
        assert_eq!(open[..last], at_rest[..last], "{form:?}");
        assert_eq!(
            corners(&mut app, size),
            stood,
            "{form:?}: the border is whole"
        );
        assert_eq!(
            last_row(&mut app, size).1,
            [31],
            "{form:?}: the cursor's blank is the row's last cell"
        );
        for _ in 0..9 {
            press(&mut app, KeyCode::Left).await;
        }
        assert_eq!(
            last_row(&mut app, size),
            (format!(":…{}", "x".repeat(30)), vec![31]),
            "{form:?}: moved back nine characters the cursor would still fall right of the row"
        );
        press(&mut app, KeyCode::Left).await;
        assert_eq!(
            last_row(&mut app, size),
            (format!(":{}", "x".repeat(31)), vec![31]),
            "{form:?}: moved back ten characters it is in the row's last cell, and the line is \
             drawn from its start"
        );
        press(&mut app, KeyCode::Esc).await;
        assert_eq!(view(&mut app, size), at_rest, "{form:?}");

        press_char(&mut app, '/').await;
        type_text(&mut app, &wide).await;
        let open = view(&mut app, size);
        let end: String = wide.chars().skip(26).map(|ch| format!("{ch} ")).collect();
        assert_eq!(
            open[last],
            format!("/… {}", end.trim_end()),
            "{form:?}: 29 cells have room for 14 characters two cells wide, and a blank \
             follows the mark"
        );
        assert!(open[last].chars().count() <= 32, "{form:?}: {open:?}");
        assert_eq!(open[..last], at_rest[..last], "{form:?}");
        assert_eq!(
            corners(&mut app, size),
            stood,
            "{form:?}: the border is whole"
        );
        assert_eq!(
            last_row(&mut app, size).1,
            [31],
            "{form:?}: the cursor's blank is the row's last cell"
        );
        press(&mut app, KeyCode::Left).await;
        assert_eq!(
            last_row(&mut app, size).1,
            [30],
            "{form:?}: on the last character, its two cells are the row's last two"
        );
        press(&mut app, KeyCode::Esc).await;
        assert_eq!(view(&mut app, size), at_rest, "{form:?}");
        assert!(form_is_open(&app, form));
    }
}

#[tokio::test]
async fn a_backward_search_line_longer_than_the_last_row_of_a_memory_form_ends_on_its_cursor() {
    let size = (40, 10);
    for form in BOTH_FORMS {
        crate::vim_textarea::reset_search_state();
        let (_stub, mut app) = opened_in("vim").await;
        open_form(&mut app, form).await;
        press(&mut app, KeyCode::Esc).await;
        let text = form_text(&app, form);
        let at_rest = view(&mut app, size);
        let last = at_rest.len() - 1;
        let stood = corners(&mut app, size);

        press_char(&mut app, '?').await;
        type_text(&mut app, "be").await;
        assert_eq!(
            last_row(&mut app, size),
            ("?be".to_string(), vec![3]),
            "{form:?}: a line that fits is drawn from its start, its cursor after it"
        );
        type_text(&mut app, &"x".repeat(38)).await;
        let open = view(&mut app, size);
        assert_eq!(
            open[last],
            format!("?…{}", "x".repeat(29)),
            "{form:?}: the line's first character, the mark, and the 29 cells before the cursor"
        );
        assert_eq!(open[..last], at_rest[..last], "{form:?}");
        assert_eq!(
            corners(&mut app, size),
            stood,
            "{form:?}: the border is whole"
        );
        assert_eq!(
            last_row(&mut app, size).1,
            [31],
            "{form:?}: the cursor's blank is the row's last cell"
        );

        press(&mut app, KeyCode::Esc).await;
        assert_eq!(view(&mut app, size), at_rest, "{form:?}");
        assert!(form_is_open(&app, form));
        assert_eq!(form_text(&app, form), text, "{form:?}");
    }
}

/// The lines a save is sent under. No character of `:undo` is in the text of
/// either form. `/be` finds `beta`, so the cursor of the text box has moved
/// when the save is sent.
const OPEN_LINES: [(char, &str); 2] = [(':', "undo"), ('/', "be")];

/// The open command line of the text box of `form`: what it holds, with its
/// first character, and where its cursor is. `None` when no line is open.
fn command_line(app: &App, form: TextForm) -> Option<(String, usize)> {
    match form {
        TextForm::Note => note_command_line(app),
        TextForm::Correction => form_box(app)
            .vim_state
            .cmdline
            .as_ref()
            .map(|line| (line.prompt(), line.cursor)),
    }
}

/// The saves of `form` the stub has seen.
fn saves(stub: &MemoryStub, form: TextForm) -> Vec<Value> {
    match form {
        TextForm::Note => notes(stub),
        TextForm::Correction => writes(stub),
    }
}

/// The save of `form` as [`open_form`] leaves it on the stub of
/// [`opened_in`], as the stub sees it.
fn the_save(form: TextForm) -> Value {
    match form {
        TextForm::Note => personal_note("fact", "alpha beta"),
        TextForm::Correction => json!({
            "target_id": "11110000-0000-0000-0000-000000000000",
            "text": "alpha beta gamma",
        }),
    }
}

/// The keys on the last row of `form` on a screen of `size`, while its text
/// box is in the mode `mode` names.
fn keys_of(form: TextForm, size: (u16, u16), mode: &str) -> String {
    match (form, size) {
        (TextForm::Note, (80, _)) => {
            format!("{mode}  ·  Tab next row  ·  Ctrl-S save  ·  Esc cancel")
        }
        (TextForm::Correction, (80, _)) => format!("{mode}  ·  Ctrl-S save  ·  Esc cancel"),
        _ => "Ctrl-S save  ·  Esc cancel".to_string(),
    }
}

/// With the text box of `form` at rest in normal mode: `opener` opens a line
/// and `typed` goes into it. The line is then open and is the form's last
/// row, in place of the row that names Ctrl-S. Returns the line.
async fn open_a_line(app: &mut App, form: TextForm, opener: char, typed: &str) -> String {
    let line = format!("{opener}{typed}");
    press_char(app, opener).await;
    type_text(app, typed).await;
    assert_eq!(
        command_line(app, form),
        Some((line.clone(), typed.len())),
        "{form:?}: {line} is open"
    );
    for size in LINE_SIZES {
        assert_eq!(
            last_row(app, size),
            (line.clone(), vec![line.len()]),
            "{form:?} on {size:?}: the last row is {line}"
        );
    }
    line
}

#[tokio::test]
async fn in_vim_mode_ctrl_s_with_a_command_line_open_sends_the_text_alone_once_and_the_form_opens_again_with_its_keys()
 {
    for (form, (opener, typed)) in BOTH_FORMS
        .into_iter()
        .flat_map(|form| OPEN_LINES.map(|line| (form, line)))
    {
        let case = format!("{form:?} with {opener}{typed}");
        crate::vim_textarea::reset_search_state();
        let (stub, mut app) = opened_in("vim").await;
        open_form(&mut app, form).await;
        press(&mut app, KeyCode::Esc).await;
        let text = form_text(&app, form);
        open_a_line(&mut app, form, opener, typed).await;

        ctrl(&mut app, 's').await;
        assert_eq!(
            saves(&stub, form),
            [the_save(form)],
            "{case}: one request, and no character of the line in it"
        );
        assert_eq!(the_save(form)["text"], text, "{case}: the text box's text");
        assert_eq!(notes(&stub).len() + writes(&stub).len(), 1, "{case}");
        assert!(!form_is_open(&app, form), "{case}: the form is closed");

        assert!(settle(&mut app).await, "{case}: the list is read again");
        assert_eq!(selected_id(&app), NEW_ID, "{case}");
        let count = match form {
            TextForm::Note => "2 items",
            TextForm::Correction => "1 item",
        };
        let rows = view(&mut app, (80, 24));
        assert_eq!(rows[..2], [LIST_HEAD, count], "{case}: the list is drawn");
        assert_eq!(rows[18..], [FILTER_HINTS, MOVE_HINTS], "{case}");

        let key = match form {
            TextForm::Note => 'a',
            TextForm::Correction => 'c',
        };
        press_char(&mut app, key).await;
        assert!(form_is_open(&app, form), "{case}: the form is open again");
        assert_eq!(command_line(&app, form), None, "{case}: no line is open");
        for size in LINE_SIZES {
            assert_eq!(
                last_row(&mut app, size),
                (keys_of(form, size, "INSERT"), Vec::new()),
                "{case} on {size:?}: the last row is the keys"
            );
        }
        assert_eq!(saves(&stub, form).len(), 1, "{case}");
        assert_eq!(list_requests(&stub).len(), 2, "{case}");
    }
}

#[tokio::test]
async fn in_vim_mode_a_save_refused_with_a_command_line_open_is_sent_once_without_the_line_and_the_line_stays_open()
 {
    let said = "memory_text_invalid: memory text must not contain NUL bytes";
    for (form, (opener, typed)) in BOTH_FORMS
        .into_iter()
        .flat_map(|form| OPEN_LINES.map(|line| (form, line)))
    {
        let case = format!("{form:?} with {opener}{typed}");
        crate::vim_textarea::reset_search_state();
        let (stub, mut app) = opened_in("vim").await;
        stub.script(&[Write::Refused(
            "memory_text_invalid",
            "memory text must not contain NUL bytes",
        )]);
        open_form(&mut app, form).await;
        press(&mut app, KeyCode::Esc).await;
        let text = form_text(&app, form);
        let line = open_a_line(&mut app, form, opener, typed).await;

        ctrl(&mut app, 's').await;
        assert_eq!(
            saves(&stub, form),
            [the_save(form)],
            "{case}: one request, and no character of the line in it"
        );
        assert_eq!(the_save(form)["text"], text, "{case}: the text box's text");
        assert_eq!(notes(&stub).len() + writes(&stub).len(), 1, "{case}");
        assert!(form_is_open(&app, form), "{case}: the form is still open");
        assert_eq!(
            command_line(&app, form),
            Some((line.clone(), typed.len())),
            "{case}: and so is the line"
        );
        for size in LINE_SIZES {
            assert_eq!(
                last_row(&mut app, size),
                (line.clone(), vec![line.len()]),
                "{case} on {size:?}: the last row is still the line"
            );
        }
        let refused = view(&mut app, (80, 24));
        assert_eq!(
            refused[18..],
            [said, line.as_str()],
            "{case}: what the save said is on the row above the line"
        );
        assert!(refused.contains(&text), "{case}: {refused:?}");

        press(&mut app, KeyCode::Esc).await;
        assert_eq!(
            command_line(&app, form),
            None,
            "{case}: Esc closes the line"
        );
        assert!(form_is_open(&app, form), "{case}: and not the form");
        for size in LINE_SIZES {
            assert_eq!(
                last_row(&mut app, size),
                (keys_of(form, size, "NORMAL"), Vec::new()),
                "{case} on {size:?}: the keys are back"
            );
        }
        assert_eq!(view(&mut app, (80, 24))[18], said, "{case}");
        assert_eq!(form_text(&app, form), text, "{case}");
        assert_eq!(saves(&stub, form).len(), 1, "{case}: nothing is sent again");
        assert_eq!(
            list_requests(&stub).len(),
            1,
            "{case}: a refusal reads no list"
        );
    }
}

/// The rows the pop-up draws between its borders on a screen of `size`, the
/// pop-up alone on an empty screen: read as [`view`] reads them.
fn pop_up_alone(app: &mut App, (width, height): (u16, u16)) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::overlay::render_overlay(frame, frame.area(), app))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    let rows: Vec<Vec<char>> = (0..height)
        .map(|y| {
            (0..width)
                .flat_map(|x| buffer[(x, y)].symbol().chars())
                .collect()
        })
        .collect();
    let (top, left) = rows
        .iter()
        .enumerate()
        .find_map(|(y, row)| row.iter().position(|cell| *cell == '┌').map(|x| (y, x)))
        .expect("the pop-up is drawn");
    let right = rows[top]
        .iter()
        .rposition(|cell| *cell == '┐')
        .expect("the pop-up's corner");
    rows[top + 1..]
        .iter()
        .take_while(|row| row[left] == '│')
        .map(|row| {
            let inside: String = row[left + 2..right].iter().collect();
            inside.trim_end().to_string()
        })
        .collect()
}

#[tokio::test]
async fn on_a_narrow_screen_left_and_right_choose_as_on_a_wide_one_and_the_chosen_choice_is_on_screen()
 {
    use crate::types::SeedMemoryNoteRow;
    let narrow = (24, 10);
    let stub = stub_with(items_now()).await;
    let mut app = opened_in_the_project(&stub).await;
    press_char(&mut app, 'a').await;
    assert_eq!(
        pop_up_alone(&mut app, narrow),
        [
            "New note: Ctrl-…",
            "  Scope  [perso…",
            "  Kind   [fact]…",
            "▸ Text",
            "",
            "Ctrl-S save",
        ],
        "16 cells of content"
    );

    press(&mut app, KeyCode::Tab).await;
    assert_eq!(pop_up_alone(&mut app, narrow)[1], "▸ Scope  [perso…");
    press(&mut app, KeyCode::Right).await;
    assert!(note_form(&app).for_project);
    assert_eq!(pop_up_alone(&mut app, narrow)[1], "▸ Scope  [seedl…");
    assert_eq!(
        view(&mut app, (80, 24))[1],
        "▸ Scope   personal  [seedling]",
        "the same choice on a wide screen"
    );
    press(&mut app, KeyCode::Left).await;
    assert!(!note_form(&app).for_project);
    assert_eq!(pop_up_alone(&mut app, narrow)[1], "▸ Scope  [perso…");
    press(&mut app, KeyCode::Right).await;

    press(&mut app, KeyCode::Tab).await;
    assert_eq!(note_form(&app).focus, SeedMemoryNoteRow::Kind);
    let kinds = [
        (KeyCode::Right, SeedMemoryKind::Decision, "▸ Kind   [decis…"),
        (
            KeyCode::Right,
            SeedMemoryKind::Obligation,
            "▸ Kind   [oblig…",
        ),
        (KeyCode::Right, SeedMemoryKind::Fact, "▸ Kind   [fact]…"),
        (
            KeyCode::Left,
            SeedMemoryKind::Obligation,
            "▸ Kind   [oblig…",
        ),
        (KeyCode::Left, SeedMemoryKind::Decision, "▸ Kind   [decis…"),
    ];
    for (key, kind, row) in kinds {
        press(&mut app, key).await;
        assert_eq!(note_form(&app).kind, kind);
        let drawn = pop_up_alone(&mut app, narrow);
        assert_eq!(drawn[2], row);
        assert_eq!(drawn[1], "  Scope  [seedl…");
    }
    assert_eq!(
        view(&mut app, (80, 24))[1..3],
        [
            "  Scope   personal  [seedling]",
            "▸ Kind    fact  [decision]  obligation",
        ],
        "the same choices on a wide screen"
    );
    assert_eq!(notes(&stub), Vec::<Value>::new());
    assert_eq!(list_requests(&stub).len(), 1);
}

/// The last row the pop-up draws between its borders on a screen of `size`,
/// the pop-up alone on an empty screen: what its cells show, with the blanks
/// at its end, and which of them, counted from its first, are drawn reversed.
fn last_row_alone(app: &mut App, (width, height): (u16, u16)) -> (String, Vec<usize>) {
    use ratatui::style::Modifier;
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::overlay::render_overlay(frame, frame.area(), app))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    let corner = |symbol: &str| {
        (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .find(|at| buffer[*at].symbol() == symbol)
            .expect("the pop-up's corner")
    };
    let (left, bottom) = corner("└");
    let (right, _) = corner("┘");
    let cells: Vec<_> = (left + 2..right - 1)
        .map(|x| &buffer[(x, bottom - 1)])
        .collect();
    let reversed = cells
        .iter()
        .enumerate()
        .filter(|(_, cell)| cell.modifier.contains(Modifier::REVERSED))
        .map(|(at, _)| at)
        .collect();
    (cells.iter().map(|cell| cell.symbol()).collect(), reversed)
}

#[tokio::test]
async fn on_a_narrow_screen_a_line_typed_past_the_last_row_of_the_new_note_starts_with_the_mark_and_ends_on_the_cursor()
 {
    let narrow = (24, 10);
    crate::vim_textarea::reset_search_state();
    let (stub, mut app) = opened_in("vim").await;
    press_char(&mut app, 'a').await;
    type_text(&mut app, "alpha beta").await;
    press(&mut app, KeyCode::Esc).await;
    let at_rest = pop_up_alone(&mut app, narrow);
    assert_eq!(at_rest.len(), 6, "16 cells of content: {at_rest:?}");

    press_char(&mut app, ':').await;
    type_text(&mut app, "s/alpha/beta/g").await;
    assert_eq!(
        last_row_alone(&mut app, narrow),
        (":s/alpha/beta/g ".to_string(), vec![15]),
        "15 characters and the cursor's blank are the row's 16 cells: the line from its start"
    );
    press_char(&mut app, 'c').await;
    assert_eq!(
        note_command_line(&app),
        Some((":s/alpha/beta/gc".to_string(), 15))
    );
    assert_eq!(
        last_row_alone(&mut app, narrow),
        (":…alpha/beta/gc ".to_string(), vec![15]),
        "one character more: the row starts with the mark and ends on the cursor"
    );
    assert_eq!(
        pop_up_alone(&mut app, narrow)[..5],
        at_rest[..5],
        "no other row moves"
    );
    type_text(&mut app, " and more").await;
    assert_eq!(
        last_row_alone(&mut app, narrow),
        (":…a/gc and more ".to_string(), vec![15]),
        "the row follows what is typed"
    );

    press(&mut app, KeyCode::Left).await;
    assert_eq!(
        last_row_alone(&mut app, narrow),
        (":…ta/gc and more".to_string(), vec![15]),
        "Left: the cursor is on the last character, and still the row's last cell"
    );
    press(&mut app, KeyCode::Home).await;
    assert_eq!(
        note_command_line(&app),
        Some((":s/alpha/beta/gc and more".to_string(), 0))
    );
    assert_eq!(
        last_row_alone(&mut app, narrow),
        (":s/alpha/beta/gc".to_string(), vec![1]),
        "Home: the line from its start, cut at the row's edge with no mark"
    );
    press(&mut app, KeyCode::End).await;
    assert_eq!(
        last_row_alone(&mut app, narrow),
        (":…a/gc and more ".to_string(), vec![15]),
        "End: the row ends on the cursor again"
    );

    press(&mut app, KeyCode::Esc).await;
    assert_eq!(
        pop_up_alone(&mut app, narrow),
        at_rest,
        "Esc closes the line and the keys are back"
    );
    assert_eq!(note_command_line(&app), None);
    assert_eq!(note_form(&app).text, "alpha beta");
    assert_eq!(notes(&stub), Vec::<Value>::new());
    assert_eq!(list_requests(&stub).len(), 1);
}
