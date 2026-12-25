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
const MOVE_HINTS: &str = "j/k select  ·  Ctrl-D/U scroll  ·  c correct  ·  d delete  ·  Esc close";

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
    large.push(MOVE_HINTS.to_string());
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
            "j/k select  ·  c correct  ·  d delete  ·  Esc close"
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
