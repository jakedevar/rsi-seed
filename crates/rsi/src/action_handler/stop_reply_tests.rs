//! An emergency stop or an invocation cancel the daemon could not confirm:
//! what the operator reads, that nothing is claimed as applied, and that the
//! policy and status are read again after every answer, an error included.
//! The last tests draw the screen: the top bar, then the notification list
//! opened with the key the top bar names, where the whole report is read.

use super::{
    cancel_model_invocation, cancel_model_invocation_within, emergency_stop_all,
    emergency_stop_all_within, invocation_read_back_line, policy_read_back_line,
    unconfirmed_stop_lines,
};
use crate::app::App;
use crate::client::{ClientError, DaemonClient, OperatorPauseLevel};
use crate::types::OverlayState;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use rsi_common::model_control::{
    CancelModelInvocationReport, ModelControlMode, ModelControlPolicyUpdateReport,
    ModelControlStatusReport, ModelInvocationStatus, ModelInvocationView,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

const SESSION_CLEAR: &str = "11111111-0000-4000-8000-000000000001";
const SESSION_ALIVE: &str = "22222222-0000-4000-8000-000000000002";
const INVOCATION_CLEAR: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const INVOCATION_UNKNOWN: &str = "cccccccc-0000-4000-8000-00000000000c";
const INVOCATION: &str = "77777777-0000-4000-8000-000000000007";

fn id(text: &str) -> Uuid {
    text.parse().expect("a UUID")
}

/// The stub daemon: the method of every request it saw, each with the number
/// of the connection it came on. Connection 0 is the App's own client; the
/// usage refresh makes its reads on a later one.
struct Stub {
    seen: Arc<Mutex<Vec<(usize, Value)>>>,
    task: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

fn method_of(request: &Value) -> String {
    request["method"].as_str().unwrap_or_default().to_owned()
}

impl Stub {
    fn requests_where(&self, own: bool) -> Vec<Value> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .filter(|(connection, _)| (*connection == 0) == own)
            .map(|(_, request)| request.clone())
            .collect()
    }

    /// The methods the App's own client sent, in order.
    fn own_methods(&self) -> Vec<String> {
        self.requests_where(true).iter().map(method_of).collect()
    }

    /// The methods sent on every other connection.
    fn refresh_methods(&self) -> Vec<String> {
        self.requests_where(false).iter().map(method_of).collect()
    }
}

/// A status report in `mode` that lists `active` as running work.
pub(super) fn status(
    mode: ModelControlMode,
    active: Vec<ModelInvocationView>,
) -> ModelControlStatusReport {
    ModelControlStatusReport {
        mode,
        mode_updated_at: Some("2026-12-25T00:00:00Z".to_string()),
        restart_required_fields: Vec::new(),
        circuit_state: "open".to_string(),
        circuit_reason: "operator".to_string(),
        circuits: Vec::new(),
        policies: Vec::new(),
        active_invocations: active,
        recent_invocations: Vec::new(),
        recent_denials: Vec::new(),
        recent_budget_alerts: Vec::new(),
    }
}

/// The Stats fixture's invocation under `invocation_id`, in `status`.
fn invocation(invocation_id: Uuid, status: ModelInvocationStatus) -> ModelInvocationView {
    let mut view = crate::model_control_stats::tests::fixture_invocation(status);
    view.record.id = invocation_id;
    view
}

fn unconfirmed(code: &str, detail: &str, targets: Value) -> Result<Value, Value> {
    Err(json!({
        "code": -32602,
        "message": format!("{code}: {detail}"),
        "data": {"code": code, "detail": detail, "targets": targets},
    }))
}

/// What the stub does with `GetModelControlStatus`.
#[derive(Clone)]
enum StatusRead {
    Answer(Value),
    Refuse,
    /// Read the request and never answer it.
    Silent,
    /// Answer the first read on the App's own connection with `late`, and
    /// only `after` that long; answer every other read with `then` at once.
    LateOnce {
        late: Value,
        after: std::time::Duration,
        then: Value,
    },
}

/// A connected one-session app on a stub socket that serves every connection:
/// `UpdateModelControlPolicy` and `CancelModelInvocation` answer `stop`,
/// `GetModelControlStatus` answers `report` (an error for `None`), and
/// anything else is method-not-found.
async fn app_on_stub(
    stop: Result<Value, Value>,
    report: Option<&ModelControlStatusReport>,
) -> (App, Stub) {
    let read = match report {
        Some(report) => StatusRead::Answer(status_json(report)),
        None => StatusRead::Refuse,
    };
    app_on_stub_reading(stop, read).await
}

pub(super) fn status_json(report: &ModelControlStatusReport) -> Value {
    serde_json::to_value(report).expect("status JSON")
}

/// [`app_on_stub`] with the stub's answer to `GetModelControlStatus` spelled
/// out by `read`.
async fn app_on_stub_reading(stop: Result<Value, Value>, read: StatusRead) -> (App, Stub) {
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;

    let seen = Arc::new(Mutex::new(Vec::<(usize, Value)>::new()));
    let recorded = seen.clone();
    let task = tokio::spawn(async move {
        for connection in 0usize.. {
            let (stream, _) = listener.accept().await.expect("client");
            let (recorded, stop, read) = (recorded.clone(), stop.clone(), read.clone());
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                let mut status_reads = 0usize;
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).expect("request JSON");
                    recorded
                        .lock()
                        .expect("seen")
                        .push((connection, request.clone()));
                    let answer = match (request["method"].as_str(), &read) {
                        (Some("UpdateModelControlPolicy" | "CancelModelInvocation"), _) => {
                            stop.clone()
                        }
                        (Some("GetModelControlStatus"), StatusRead::Silent) => continue,
                        (Some("GetModelControlStatus"), StatusRead::Answer(report)) => {
                            Ok(report.clone())
                        }
                        (Some("GetModelControlStatus"), StatusRead::Refuse) => {
                            Err(json!({"code": -32000, "message": "status read refused"}))
                        }
                        (
                            Some("GetModelControlStatus"),
                            StatusRead::LateOnce { late, after, then },
                        ) => {
                            status_reads += 1;
                            let first_own_read = connection == 0 && status_reads == 1;
                            if first_own_read {
                                tokio::time::sleep(*after).await;
                            }
                            Ok(if first_own_read { late } else { then }.clone())
                        }
                        _ => Err(json!({"code": -32601, "message": "Method not found"})),
                    };
                    let mut response = json!({"jsonrpc": "2.0", "id": request["id"]});
                    match answer {
                        Ok(result) => response["result"] = result,
                        Err(error) => response["error"] = error,
                    }
                    if writer
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    (
        app,
        Stub {
            seen,
            task,
            _directory: directory,
        },
    )
}

/// Receive and apply the bootstrap's events, as the event loop does, until the
/// usage refresh the stop started has reported.
pub(super) async fn finish_the_usage_refresh(app: &mut App) {
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), app.bootstrap.recv())
            .await
            .expect("the usage refresh reports")
            .expect("the bootstrap channel is open");
        let refreshed = matches!(
            event,
            crate::app::bootstrap::BootstrapEvent::UsageRefresh { .. }
        );
        app.apply_bootstrap_event(event);
        if refreshed {
            return;
        }
    }
}

pub(super) fn toasts(app: &App) -> Vec<String> {
    crate::app::app_test_helpers::notification_texts(app)
}

fn three_targets() -> Value {
    json!([
        {"session_id": SESSION_CLEAR, "invocation_id": INVOCATION_CLEAR,
         "state": "clear", "reason": "process group exited"},
        {"session_id": SESSION_ALIVE, "state": "alive",
         "reason": "pid 4242 still running after the kill"},
        {"invocation_id": INVOCATION_UNKNOWN, "state": "unknown",
         "reason": "no process record"},
    ])
}

#[tokio::test]
async fn an_unconfirmed_emergency_stop_names_every_target_and_reads_the_policy_back() {
    let report = status(
        ModelControlMode::StopAll,
        vec![invocation(id(INVOCATION), ModelInvocationStatus::Running)],
    );
    let stop = unconfirmed(
        "emergency_stop_unconfirmed",
        "2 of 3 targets are not proven gone",
        three_targets(),
    );
    let (mut app, stub) = app_on_stub(stop, Some(&report)).await;

    emergency_stop_all(&mut app).await;

    assert_eq!(
        toasts(&app),
        [
            "Emergency stop NOT confirmed: 2 of 3 targets are not proven gone\n\
             Process exits: 1 alive, 1 unknown, 1 clear of 3 targets\n\
             Policy mode read back: stop-all; active invocations listed: 1\n\
             session 11111111 (invocation aaaaaaaa) clear: process group exited\n\
             session 22222222 alive: pid 4242 still running after the kill\n\
             invocation cccccccc unknown: no process record"
        ]
    );
    assert_eq!(
        stub.own_methods(),
        ["UpdateModelControlPolicy", "GetModelControlStatus"]
    );
    let sent = &stub.requests_where(true)[0]["params"];
    assert_eq!(sent["interrupt_active"], json!(true));
    assert!(
        app.operator_pauses.is_empty(),
        "no pause is recorded for a stop the daemon did not confirm"
    );
    assert_eq!(
        app.cached_model_control_status.as_ref().map(|s| s.mode),
        Some(ModelControlMode::StopAll),
        "the mode read back is kept"
    );

    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    let refresh = stub.refresh_methods();
    assert!(
        refresh.iter().any(|method| method == "GetUsageStats")
            && refresh
                .iter()
                .any(|method| method == "GetModelControlStatus"),
        "{refresh:?}"
    );
}

#[tokio::test]
async fn an_unconfirmed_invocation_cancel_names_its_targets_and_reads_the_invocation_back() {
    let report = status(
        ModelControlMode::Normal,
        vec![invocation(
            id(INVOCATION),
            ModelInvocationStatus::CancellationRequested,
        )],
    );
    let targets = json!([
        {"session_id": SESSION_CLEAR, "invocation_id": INVOCATION,
         "state": "clear", "reason": "turn shim exited"},
        {"session_id": SESSION_ALIVE, "invocation_id": INVOCATION,
         "state": "alive", "reason": "pid 4242 still running"},
        {"invocation_id": INVOCATION, "state": "unknown", "reason": "no process record"},
    ]);
    let stop = unconfirmed(
        "provider_stop_unconfirmed",
        "the provider process did not exit in time",
        targets,
    );
    let (mut app, stub) = app_on_stub(stop, Some(&report)).await;

    cancel_model_invocation(&mut app, id(INVOCATION)).await;

    assert_eq!(
        toasts(&app),
        [
            "Cancel of invocation 77777777 NOT confirmed: the provider process did not exit in time\n\
             Process exits: 1 alive, 1 unknown, 1 clear of 3 targets\n\
             Invocation 77777777 read back: Stopping (active list)\n\
             session 11111111 (invocation 77777777) clear: turn shim exited\n\
             session 22222222 (invocation 77777777) alive: pid 4242 still running\n\
             invocation 77777777 unknown: no process record"
        ]
    );
    assert_eq!(
        stub.own_methods(),
        ["CancelModelInvocation", "GetModelControlStatus"]
    );

    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    let refresh = stub.refresh_methods();
    assert!(
        refresh.iter().any(|method| method == "GetUsageStats")
            && refresh
                .iter()
                .any(|method| method == "GetModelControlStatus"),
        "{refresh:?}"
    );
}

#[tokio::test]
async fn a_confirmed_emergency_stop_and_a_confirmed_cancel_are_unchanged() {
    let session_id = id(SESSION_ALIVE);
    let report = status(ModelControlMode::StopAll, Vec::new());
    let applied = ModelControlPolicyUpdateReport {
        previous_mode: ModelControlMode::Normal,
        current_mode: ModelControlMode::StopAll,
        updated_at: "2026-12-25T00:00:00Z".to_string(),
        live_applied: true,
        restart_required_fields: Vec::new(),
        interrupted_sessions: vec![session_id],
        requested_invocations: Vec::new(),
        cancelled_invocations: vec![id(INVOCATION_CLEAR), id(INVOCATION_UNKNOWN)],
        skipped_invocations: Vec::new(),
        skipped_details: Vec::new(),
    };
    let stop = Ok(serde_json::to_value(&applied).expect("report JSON"));
    let (mut app, stub) = app_on_stub(stop, Some(&report)).await;

    emergency_stop_all(&mut app).await;

    assert_eq!(
        toasts(&app),
        ["Emergency stop applied: 2 cancelled, 1 interrupted"]
    );
    assert_eq!(stub.own_methods(), ["UpdateModelControlPolicy"]);
    assert_eq!(
        app.operator_pauses.get(&session_id),
        Some(&OperatorPauseLevel::Hard)
    );
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    assert!(
        stub.refresh_methods()
            .iter()
            .any(|method| method == "GetModelControlStatus"),
        "{:?}",
        stub.refresh_methods()
    );

    let cancelled = CancelModelInvocationReport {
        invocation_id: id(INVOCATION),
        request_recorded: true,
        already_requested: false,
        cancelled: true,
        mechanism: "interrupt_session".to_string(),
        session_id: Some(session_id),
        final_status: ModelInvocationStatus::Cancelled,
        message: "cancelled".to_string(),
    };
    let stop = Ok(serde_json::to_value(&cancelled).expect("report JSON"));
    let (mut app, stub) = app_on_stub(stop, Some(&report)).await;

    cancel_model_invocation(&mut app, id(INVOCATION)).await;

    assert_eq!(
        toasts(&app),
        ["Invocation 77777777 cancelled via interrupt_session"]
    );
    assert_eq!(stub.own_methods(), ["CancelModelInvocation"]);
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    assert!(
        stub.refresh_methods()
            .iter()
            .any(|method| method == "GetModelControlStatus"),
        "{:?}",
        stub.refresh_methods()
    );
}

#[tokio::test]
async fn any_other_stop_error_keeps_its_plain_line_and_the_policy_is_read_again() {
    let report = status(ModelControlMode::DenyPaid, Vec::new());
    let refused = || Err(json!({"code": -32000, "message": "store busy"}));

    let (mut app, stub) = app_on_stub(refused(), Some(&report)).await;
    emergency_stop_all(&mut app).await;
    assert_eq!(
        toasts(&app),
        ["Failed to apply emergency stop: RPC error (-32000): store busy"]
    );
    assert_eq!(stub.own_methods(), ["UpdateModelControlPolicy"]);
    assert!(app.cached_model_control_status.is_none());
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    assert_eq!(
        app.cached_model_control_status.as_ref().map(|s| s.mode),
        Some(ModelControlMode::DenyPaid),
        "the refresh after the error brought the daemon's mode"
    );

    let (mut app, stub) = app_on_stub(refused(), Some(&report)).await;
    cancel_model_invocation(&mut app, id(INVOCATION)).await;
    assert_eq!(
        toasts(&app),
        ["Failed to cancel model invocation: RPC error (-32000): store busy"]
    );
    assert_eq!(stub.own_methods(), ["CancelModelInvocation"]);
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    assert_eq!(
        app.cached_model_control_status.as_ref().map(|s| s.mode),
        Some(ModelControlMode::DenyPaid)
    );
}

#[tokio::test]
async fn a_read_back_that_fails_says_so_and_names_no_mode() {
    let stop = unconfirmed(
        "emergency_stop_unconfirmed",
        "1 of 1 targets is not proven gone",
        json!([{"session_id": SESSION_ALIVE, "state": "alive", "reason": "still running"}]),
    );
    let (mut app, stub) = app_on_stub(stop, None).await;

    emergency_stop_all(&mut app).await;
    stub.task.abort();

    assert_eq!(
        toasts(&app),
        [
            "Emergency stop NOT confirmed: 1 of 1 targets is not proven gone\n\
             Process exits: 1 alive, 0 unknown, 0 clear of 1 target\n\
             Policy mode could not be read back: RPC error (-32000): status read refused\n\
             session 22222222 alive: still running"
        ]
    );
    assert!(app.cached_model_control_status.is_none());
}

fn rpc_error(data: Value) -> ClientError {
    ClientError::Rpc {
        code: -32602,
        message: "stop unconfirmed".to_string(),
        data: Some(data),
    }
}

#[test]
fn an_answer_without_readable_targets_still_says_not_confirmed() {
    let read_back = || "Policy mode read back: normal; active invocations listed: 0".to_string();
    let absent = rpc_error(json!({"code": "emergency_stop_unconfirmed"}));
    assert_eq!(
        unconfirmed_stop_lines(&absent, "Emergency stop", read_back()),
        [
            "Emergency stop NOT confirmed: the daemon gave no detail",
            "Process exits: the daemon's answer names no readable target",
            "Policy mode read back: normal; active invocations listed: 0",
        ]
    );
    // One entry without a state makes the whole list unreadable.
    let malformed = rpc_error(json!({
        "code": "emergency_stop_unconfirmed", "detail": "timed out",
        "targets": [{"state": "alive", "reason": "running"}, {"reason": "no state"}],
    }));
    assert_eq!(
        unconfirmed_stop_lines(&malformed, "Emergency stop", read_back()),
        [
            "Emergency stop NOT confirmed: timed out",
            "Process exits: the daemon's answer names no readable target",
            "Policy mode read back: normal; active invocations listed: 0",
        ]
    );
}

#[test]
fn a_state_the_terminal_does_not_know_counts_as_unknown_and_is_shown_as_sent() {
    let error = rpc_error(json!({
        "code": "emergency_stop_unconfirmed", "detail": "timed out",
        "targets": [
            {"state": "exiting", "reason": "signal sent"},
            {"session_id": SESSION_CLEAR, "state": "clear", "reason": "exited"},
        ],
    }));
    assert_eq!(
        unconfirmed_stop_lines(&error, "Emergency stop", "read back".to_string()),
        [
            "Emergency stop NOT confirmed: timed out",
            "Process exits: 0 alive, 1 unknown, 1 clear of 2 targets",
            "read back",
            "unnamed target exiting: signal sent",
            "session 11111111 clear: exited",
        ]
    );
}

#[test]
fn the_read_back_lines_name_the_mode_and_where_the_invocation_is_listed() {
    let wanted = id(INVOCATION);
    let mut report = status(ModelControlMode::LocalOnly, Vec::new());
    assert_eq!(
        policy_read_back_line(&report),
        "Policy mode read back: local-only; active invocations listed: 0"
    );
    assert_eq!(
        invocation_read_back_line(&report, wanted),
        "Invocation 77777777 read back: not in the daemon's active or recent list"
    );
    report.recent_invocations = vec![invocation(wanted, ModelInvocationStatus::Cancelled)];
    assert_eq!(
        invocation_read_back_line(&report, wanted),
        "Invocation 77777777 read back: Stopped (recent list)"
    );
    report.active_invocations = vec![invocation(wanted, ModelInvocationStatus::Running)];
    assert_eq!(
        invocation_read_back_line(&report, wanted),
        "Invocation 77777777 read back: Running (active list)"
    );
}

// What the operator can read on the screen after a stop the daemon could not
// confirm (lane 9b): the top bar, then the notification list opened with the
// key the top bar names.

/// The whole screen after one full draw, one string per row and one
/// character per cell.
fn screen(app: &mut App, (width, height): (u16, u16)) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

/// One frame as the event loop makes it: the tick, then the whole screen.
fn frame(app: &mut App, size: (u16, u16)) -> Vec<String> {
    app.dismiss_notices_of_a_left_screen();
    app.expire_notifications();
    screen(app, size)
}

/// What the notification list shows inside its border and margins: one
/// string per row, top to bottom, without the blank cells at its end.
fn list_text(rows: &[String]) -> Vec<String> {
    let width = rows[0].chars().count();
    let popup_width = 78.min(width - 4);
    let (top, title_at) = rows
        .iter()
        .enumerate()
        .find_map(|(y, row)| Some((y, row.find(" Notifications ")?)))
        .expect("the list's title");
    let left = rows[top][..title_at].chars().count() - 1;
    rows[top + 1..]
        .iter()
        .take_while(|row| row.chars().nth(left) == Some('│'))
        .map(|row| {
            let cells: String = row.chars().skip(left + 3).take(popup_width - 6).collect();
            cells.trim_end().to_owned()
        })
        .collect()
}

/// The selected notice's row of marks, age and position.
fn selected_meta(list: &[String]) -> &str {
    list.iter()
        .find(|row| row.starts_with("› "))
        .expect("the selected notice")
}

/// The rows of the selected notice's text: from under its row of marks to the
/// next blank row.
fn selected_text(list: &[String]) -> Vec<String> {
    let meta = list
        .iter()
        .position(|row| row.starts_with("› "))
        .expect("the selected notice");
    list[meta + 1..]
        .iter()
        .take_while(|row| !row.is_empty())
        .cloned()
        .collect()
}

async fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    crate::event::step_once(app, KeyEvent::new(code, modifiers)).await;
}

/// Open the notification list with the key the top bar names: one key.
async fn open_the_list_with_the_named_key(app: &mut App) {
    assert_eq!(crate::ui::notification_list_key(), "Space n");
    press(app, KeyCode::Char(' '), KeyModifiers::NONE).await;
    press(app, KeyCode::Char('n'), KeyModifiers::NONE).await;
    assert!(
        matches!(
            app.overlay,
            OverlayState::NotificationBrowser {
                selected_index: 0,
                scroll_offset: 0,
            }
        ),
        "Space n opens the notification list on its newest notice"
    );
}

/// Three targets; the reason of the alive one is longer than a row of the
/// list at either size.
fn three_targets_one_long_reason() -> Value {
    json!([
        {"session_id": SESSION_CLEAR, "invocation_id": INVOCATION_CLEAR,
         "state": "clear", "reason": "process group exited"},
        {"session_id": SESSION_ALIVE, "state": "alive",
         "reason": "pid 4242 still running after the kill; 2 children of its process group remain"},
        {"invocation_id": INVOCATION_UNKNOWN, "state": "unknown",
         "reason": "no process record"},
    ])
}

#[tokio::test]
async fn an_unconfirmed_emergency_stop_is_read_whole_on_the_screen_at_both_sizes() {
    for (size, top_bar) in [
        (
            (100u16, 30u16),
            "Emergency stop NOT confirmed: 2 of 3 targets are not proven gone · Space n: more",
        ),
        (
            (80, 24),
            "Emergency stop NOT confirmed: 2 of 3 targets ar… · Space n: more",
        ),
    ] {
        let report = status(
            ModelControlMode::StopAll,
            vec![invocation(id(INVOCATION), ModelInvocationStatus::Running)],
        );
        let stop = unconfirmed(
            "emergency_stop_unconfirmed",
            "2 of 3 targets are not proven gone",
            three_targets_one_long_reason(),
        );
        let (mut app, stub) = app_on_stub(stop, Some(&report)).await;
        emergency_stop_all(&mut app).await;

        let rows = frame(&mut app, size);
        assert!(rows[0].contains(top_bar), "{size:?}: {:?}", rows[0]);

        open_the_list_with_the_named_key(&mut app).await;
        let list = list_text(&frame(&mut app, size));
        assert_eq!(
            selected_text(&list),
            [
                "    Emergency stop NOT confirmed: 2 of 3 targets are not proven gone",
                "    Process exits: 1 alive, 1 unknown, 1 clear of 3 targets",
                "    Policy mode read back: stop-all; active invocations listed: 1",
                "    session 11111111 (invocation aaaaaaaa) clear: process group exited",
                "    session 22222222 alive: pid 4242 still running after the kill; 2",
                "      children of its process group remain",
                "    invocation cccccccc unknown: no process record",
            ],
            "{size:?}"
        );
        stub.task.abort();
    }
}

#[tokio::test]
async fn an_unconfirmed_invocation_cancel_is_read_whole_on_the_screen_at_both_sizes() {
    let at_100x30 = [
        "    Cancel of invocation 77777777 NOT confirmed: the provider process",
        "      did not exit in time",
        "    Process exits: 1 alive, 1 unknown, 1 clear of 3 targets",
        "    Invocation 77777777 read back: Stopping (active list)",
        "    session 11111111 (invocation 77777777) clear: turn shim exited",
        "    session 22222222 (invocation 77777777) alive: pid 4242 still running",
        "    invocation 77777777 unknown: no process record",
    ]
    .as_slice();
    let at_80x24 = [
        "    Cancel of invocation 77777777 NOT confirmed: the provider",
        "      process did not exit in time",
        "    Process exits: 1 alive, 1 unknown, 1 clear of 3 targets",
        "    Invocation 77777777 read back: Stopping (active list)",
        "    session 11111111 (invocation 77777777) clear: turn shim exited",
        "    session 22222222 (invocation 77777777) alive: pid 4242 still",
        "      running",
        "    invocation 77777777 unknown: no process record",
    ]
    .as_slice();
    for (size, top_bar, text) in [
        (
            (100u16, 30u16),
            "Cancel of invocation 77777777 NOT confirmed: the provider process d… · Space n: more",
            at_100x30,
        ),
        (
            (80, 24),
            "Cancel of invocation 77777777 NOT confirmed: th… · Space n: more",
            at_80x24,
        ),
    ] {
        let report = status(
            ModelControlMode::Normal,
            vec![invocation(
                id(INVOCATION),
                ModelInvocationStatus::CancellationRequested,
            )],
        );
        let targets = json!([
            {"session_id": SESSION_CLEAR, "invocation_id": INVOCATION,
             "state": "clear", "reason": "turn shim exited"},
            {"session_id": SESSION_ALIVE, "invocation_id": INVOCATION,
             "state": "alive", "reason": "pid 4242 still running"},
            {"invocation_id": INVOCATION, "state": "unknown", "reason": "no process record"},
        ]);
        let stop = unconfirmed(
            "provider_stop_unconfirmed",
            "the provider process did not exit in time",
            targets,
        );
        let (mut app, stub) = app_on_stub(stop, Some(&report)).await;
        cancel_model_invocation(&mut app, id(INVOCATION)).await;

        let rows = frame(&mut app, size);
        assert!(rows[0].contains(top_bar), "{size:?}: {:?}", rows[0]);

        open_the_list_with_the_named_key(&mut app).await;
        let list = list_text(&frame(&mut app, size));
        assert_eq!(selected_text(&list), text, "{size:?}");
        stub.task.abort();
    }
}

/// Forty targets, sessions 00000001 to 00000028 (hexadecimal), in turn alive,
/// unknown and clear.
fn forty_targets() -> Value {
    let states = ["alive", "unknown", "clear"];
    let targets = (1..=40usize).map(|n| {
        let state = states[(n - 1) % 3];
        json!({
            "session_id": format!("{n:08x}-0000-4000-8000-000000000000"),
            "state": state,
            "reason": format!("target {n} of 40"),
        })
    });
    Value::Array(targets.collect())
}

#[tokio::test]
async fn forty_targets_are_reached_by_scrolling_and_so_is_the_first_part_again() {
    let report = status(ModelControlMode::StopAll, Vec::new());
    let stop = unconfirmed(
        "emergency_stop_unconfirmed",
        "27 of 40 targets are not proven gone",
        forty_targets(),
    );
    let (mut app, stub) = app_on_stub(stop, Some(&report)).await;
    emergency_stop_all(&mut app).await;
    let size = (80, 24);
    let first_part = "    Emergency stop NOT confirmed: 27 of 40 targets are not proven gone";

    open_the_list_with_the_named_key(&mut app).await;
    let list = list_text(&frame(&mut app, size));
    assert!(
        selected_meta(&list).ends_with("  ·  rows 1-14 of 43"),
        "{list:?}"
    );
    let text = selected_text(&list);
    assert_eq!(text.len(), 14);
    assert_eq!(text[0], first_part);
    assert_eq!(
        text[1],
        "    Process exits: 14 alive, 13 unknown, 13 clear of 40 targets"
    );
    assert_eq!(
        text[2],
        "    Policy mode read back: stop-all; active invocations listed: 0"
    );
    assert_eq!(text[3], "    session 00000001 alive: target 1 of 40");
    assert_eq!(text[13], "    session 0000000b unknown: target 11 of 40");
    assert!(
        list.iter().any(|row| row.contains("Ctrl-D/U scroll")),
        "the list names the scroll keys: {list:?}"
    );

    press(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL).await;
    let list = list_text(&frame(&mut app, size));
    assert!(
        selected_meta(&list).ends_with("  ·  rows 9-22 of 43"),
        "{list:?}"
    );
    for _ in 0..3 {
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE).await;
    }
    let list = list_text(&frame(&mut app, size));
    assert!(
        selected_meta(&list).ends_with("  ·  rows 30-43 of 43"),
        "{list:?}"
    );
    let text = selected_text(&list);
    assert_eq!(text[0], "    session 0000001b clear: target 27 of 40");
    assert_eq!(text[13], "    session 00000028 alive: target 40 of 40");

    for _ in 0..4 {
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL).await;
    }
    let list = list_text(&frame(&mut app, size));
    assert_eq!(selected_text(&list)[0], first_part);

    // A taller terminal shows more of the same report at once.
    let list = list_text(&frame(&mut app, (100, 30)));
    assert!(
        selected_meta(&list).ends_with("  ·  rows 1-20 of 43"),
        "{list:?}"
    );
    assert_eq!(selected_text(&list)[0], first_part);
    stub.task.abort();
}

// The read back after an unconfirmed stop has a bound of its own (lane 12).
// The tests pass a bound of one second; the key path passes ten.

const ONE_SECOND: std::time::Duration = std::time::Duration::from_secs(1);

#[tokio::test]
async fn a_read_back_the_daemon_never_answers_ends_at_its_bound_and_the_report_says_so() {
    let stop = unconfirmed(
        "provider_stop_unconfirmed",
        "the provider process did not exit in time",
        json!([{"session_id": SESSION_ALIVE, "invocation_id": INVOCATION,
                "state": "alive", "reason": "pid 4242 still running"}]),
    );
    let (mut app, stub) = app_on_stub_reading(stop, StatusRead::Silent).await;

    let started = std::time::Instant::now();
    cancel_model_invocation_within(&mut app, id(INVOCATION), ONE_SECOND).await;
    let waited = started.elapsed();

    assert!(
        waited >= ONE_SECOND && waited < std::time::Duration::from_secs(5),
        "the key path came back after {waited:?}"
    );
    assert_eq!(
        toasts(&app),
        [
            "Cancel of invocation 77777777 NOT confirmed: the provider process did not exit in time\n\
             Process exits: 1 alive, 0 unknown, 0 clear of 1 target\n\
             Invocation 77777777 could not be read back: no reply from the daemon in 1 s\n\
             session 22222222 (invocation 77777777) alive: pid 4242 still running"
        ]
    );
    assert_eq!(
        stub.own_methods(),
        ["CancelModelInvocation", "GetModelControlStatus"]
    );
    assert!(
        app.cached_model_control_status.is_none(),
        "no status is kept from a read that was not answered"
    );

    // The report on the screen, in the list the top bar names.
    open_the_list_with_the_named_key(&mut app).await;
    let at_100x30 = [
        "    Cancel of invocation 77777777 NOT confirmed: the provider process",
        "      did not exit in time",
        "    Process exits: 1 alive, 0 unknown, 0 clear of 1 target",
        "    Invocation 77777777 could not be read back: no reply from the",
        "      daemon in 1 s",
        "    session 22222222 (invocation 77777777) alive: pid 4242 still running",
    ];
    let at_80x24 = [
        "    Cancel of invocation 77777777 NOT confirmed: the provider",
        "      process did not exit in time",
        "    Process exits: 1 alive, 0 unknown, 0 clear of 1 target",
        "    Invocation 77777777 could not be read back: no reply from the",
        "      daemon in 1 s",
        "    session 22222222 (invocation 77777777) alive: pid 4242 still",
        "      running",
    ];
    assert_eq!(
        selected_text(&list_text(&frame(&mut app, (100, 30)))),
        at_100x30
    );
    assert_eq!(
        selected_text(&list_text(&frame(&mut app, (80, 24)))),
        at_80x24
    );
    stub.task.abort();
}

#[tokio::test]
async fn a_read_back_answered_after_its_bound_is_not_taken_for_the_next_read() {
    let late = status(ModelControlMode::DenyPaid, Vec::new());
    let then = status(
        ModelControlMode::StopAll,
        vec![invocation(id(INVOCATION), ModelInvocationStatus::Running)],
    );
    let stop = unconfirmed(
        "emergency_stop_unconfirmed",
        "1 of 1 targets is not proven gone",
        json!([{"session_id": SESSION_ALIVE, "state": "alive", "reason": "still running"}]),
    );
    let read = StatusRead::LateOnce {
        late: status_json(&late),
        after: std::time::Duration::from_millis(1500),
        then: status_json(&then),
    };
    let (mut app, stub) = app_on_stub_reading(stop, read).await;

    let started = std::time::Instant::now();
    emergency_stop_all_within(&mut app, ONE_SECOND).await;
    let waited = started.elapsed();

    assert!(
        waited >= ONE_SECOND && waited < std::time::Duration::from_secs(5),
        "the key path came back after {waited:?}"
    );
    let timed_out = "Emergency stop NOT confirmed: 1 of 1 targets is not proven gone\n\
                     Process exits: 1 alive, 0 unknown, 0 clear of 1 target\n\
                     Policy mode could not be read back: no reply from the daemon in 1 s\n\
                     session 22222222 alive: still running";
    assert_eq!(toasts(&app), [timed_out]);
    assert!(app.cached_model_control_status.is_none());

    // The next stop goes out on the same connection. The late answer to the
    // first read comes in before the stop's own answer; the client drops it
    // by its id, and the mode read back is the answer to the second read.
    emergency_stop_all_within(&mut app, ONE_SECOND).await;
    stub.task.abort();
    assert_eq!(
        stub.own_methods(),
        [
            "UpdateModelControlPolicy",
            "GetModelControlStatus",
            "UpdateModelControlPolicy",
            "GetModelControlStatus"
        ]
    );
    assert_eq!(
        toasts(&app),
        [
            timed_out,
            "Emergency stop NOT confirmed: 1 of 1 targets is not proven gone\n\
             Process exits: 1 alive, 0 unknown, 0 clear of 1 target\n\
             Policy mode read back: stop-all; active invocations listed: 1\n\
             session 22222222 alive: still running"
        ]
    );
    assert_eq!(
        app.cached_model_control_status.as_ref().map(|s| s.mode),
        Some(ModelControlMode::StopAll)
    );
}

/// The daemon's answer to a policy update it applied, with `mode` in force.
fn applied_update(mode: ModelControlMode) -> Result<Value, Value> {
    let report = ModelControlPolicyUpdateReport {
        previous_mode: ModelControlMode::Normal,
        current_mode: mode,
        updated_at: "2026-12-25T00:00:00Z".to_string(),
        live_applied: true,
        restart_required_fields: Vec::new(),
        interrupted_sessions: Vec::new(),
        requested_invocations: Vec::new(),
        cancelled_invocations: Vec::new(),
        skipped_invocations: Vec::new(),
        skipped_details: Vec::new(),
    };
    Ok(serde_json::to_value(&report).expect("report JSON"))
}

/// A budget policy for one provider, or for everything, that sets no limit.
pub(super) fn budget_policy(
    provider: Option<&str>,
) -> rsi_common::model_control::ModelBudgetPolicy {
    use rsi_common::model_control::BudgetScopeKind;
    rsi_common::model_control::ModelBudgetPolicy {
        scope_kind: match provider {
            Some(_) => BudgetScopeKind::Provider,
            None => BudgetScopeKind::Global,
        },
        scope_id: provider.map(str::to_string),
        purpose: None,
        model_tier: None,
        effort: None,
        ceiling_model_tier: None,
        ceiling_effort: None,
        max_calls: None,
        max_total_tokens: None,
        max_input_tokens: None,
        max_output_tokens: None,
        max_cache_creation_tokens: None,
        max_cache_read_tokens: None,
        max_reasoning_tokens: None,
        max_embedding_inputs: None,
        max_wall_time_ms: None,
        max_concurrency: None,
        max_retries: None,
        max_calls_per_window: None,
        rate_window_seconds: None,
        alert_threshold_ratio: None,
    }
}

/// Delete the policy the Budgets list shows on row `row`, as the delete key
/// does: the delete names the policy the row shows, not the row.
pub(super) async fn delete_the_policy_of_row(app: &mut App, row: usize) {
    let shown = app
        .cached_model_control_status
        .as_ref()
        .expect("a status is shown")
        .policies[row]
        .clone();
    super::delete_model_budget_policy(app, shown).await;
}

/// The longest a key path may take here when it waits for its write alone.
/// The usage refresh, which makes the read back, ends at 3 s of its own.
const NO_READ_IS_AWAITED: std::time::Duration = std::time::Duration::from_secs(1);

#[tokio::test]
async fn a_plain_mode_change_awaits_no_read_back_and_a_silent_daemon_is_named_after_3_s() {
    let (mut app, stub) = app_on_stub_reading(
        applied_update(ModelControlMode::DenyPaid),
        StatusRead::Silent,
    )
    .await;
    app.cached_model_control_status = Some(status(ModelControlMode::Normal, Vec::new()));

    let started = std::time::Instant::now();
    let answer = super::set_model_control_mode(&mut app, "deny-paid").await;
    let waited = started.elapsed();

    assert_eq!(answer, Ok("Model control mode: deny-paid".to_string()));
    assert!(
        waited < NO_READ_IS_AWAITED,
        "the mode change waited {waited:?} on a daemon that never answers a status read"
    );
    assert_eq!(
        stub.own_methods(),
        ["UpdateModelControlPolicy"],
        "the App's own connection carries the write and no read"
    );
    assert_eq!(
        app.cached_model_control_status.as_ref().map(|s| s.mode),
        Some(ModelControlMode::DenyPaid),
        "the mode the daemon's answer names is shown at once"
    );
    assert_eq!(toasts(&app), Vec::<String>::new());

    let started = std::time::Instant::now();
    finish_the_usage_refresh(&mut app).await;
    let waited = started.elapsed();
    stub.task.abort();
    assert!(
        waited >= std::time::Duration::from_secs(2) && waited < std::time::Duration::from_secs(5),
        "the read back ends at the refresh's own bound of 3 s: {waited:?}"
    );
    assert_eq!(toasts(&app), ["Daemon busy (no reply in 3 s); try again"]);
    let refresh = stub.refresh_methods();
    assert!(
        refresh
            .iter()
            .any(|method| method == "GetModelControlStatus"),
        "the read back was asked for on the refresh's connection: {refresh:?}"
    );
    assert_eq!(
        app.cached_model_control_status.as_ref().map(|s| s.mode),
        Some(ModelControlMode::DenyPaid),
        "the last status shown is kept"
    );
}

#[tokio::test]
async fn a_budget_edit_awaits_no_read_back_on_the_key_path() {
    let (mut app, stub) =
        app_on_stub_reading(applied_update(ModelControlMode::Normal), StatusRead::Silent).await;
    let mut shown = status(ModelControlMode::Normal, Vec::new());
    shown.policies = vec![budget_policy(Some("first"))];
    app.cached_model_control_status = Some(shown);

    let started = std::time::Instant::now();
    super::submit_model_budget_policy(&mut app, budget_policy(None), None).await;
    let saved = toasts(&app);
    delete_the_policy_of_row(&mut app, 0).await;
    let deleted = toasts(&app);
    let waited = started.elapsed();
    stub.task.abort();

    assert!(
        waited < NO_READ_IS_AWAITED,
        "the two edits waited {waited:?} on a daemon that never answers a status read"
    );
    assert_eq!(saved, ["Budget policy saved: global/*"]);
    assert!(
        deleted
            .last()
            .is_some_and(|line| line.ends_with("Deleted budget policy: provider/first")),
        "{deleted:?}"
    );
    assert_eq!(
        stub.own_methods(),
        ["UpdateModelControlPolicy", "UpdateModelControlPolicy"],
        "the App's own connection carries the two writes and no read"
    );
    let sent = stub.requests_where(true);
    assert_eq!(sent[0]["params"]["replace_policies"], json!(true));
    assert_eq!(
        sent[0]["params"]["policies"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(
        sent[1]["params"]["policies"].as_array().map(Vec::len),
        Some(1),
        "the delete keeps the policy that was saved a moment before"
    );
}
