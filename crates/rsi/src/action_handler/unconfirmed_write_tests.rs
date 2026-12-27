//! A model-control mode change, a budget policy save and a budget policy
//! delete whose answer did not come, and the same three refused and accepted:
//! what the operator reads, that the status is read again on a connection of
//! its own, and that the terminal does not send the write a second time.
//! Then the hold: a budget edit is not sent while a status read is owed
//! since a write the daemon did not confirm. Then what the terminal holds
//! after a write: a status read that started before it is not applied, a
//! save and a delete name their policy and not a row, and no budget edit
//! takes an emergency stop or a mode change back.

use super::stop_reply_tests::{
    budget_policy, delete_the_policy_of_row, finish_the_usage_refresh, status, status_json, toasts,
};
use super::{
    apply_pending_settings, delete_model_budget_policy, emergency_stop_all,
    submit_model_budget_policy,
};
use crate::app::App;
use crate::client::DaemonClient;
use crate::settings::DaemonFeatureValue;
use crate::settings_registry::SettingsSection;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use rsi_common::model_control::{
    ModelControlMode, ModelControlPolicyUpdateReport, ModelControlStatusReport,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const MODE_NOT_CONFIRMED: &str = "Model control mode change not confirmed by the daemon \
     (Connection closed by daemon); reading the status again";
const SAVE_NOT_CONFIRMED: &str = "Budget policy save not confirmed by the daemon \
     (Connection closed by daemon); reading the status again";
const DELETE_NOT_CONFIRMED: &str = "Budget policy delete not confirmed by the daemon \
     (Connection closed by daemon); reading the status again";

/// What the stub does with one `UpdateModelControlPolicy`.
#[derive(Clone, Copy, PartialEq)]
enum Write {
    /// Store it and answer.
    Stored,
    /// Store it, then end the connection without an answer.
    StoredThenLost,
    /// Store it, then answer `emergency_stop_unconfirmed`, as a daemon does
    /// that set the stop mode and could not prove every process gone.
    StoredThenNotConfirmed,
    /// End the connection without an answer and store nothing.
    Lost,
    /// Answer with a refusal and store nothing.
    Refused,
}

/// The stub daemon's record: the mode and the budget list it holds, what it
/// does with each write in the order they arrive (a write past the end of
/// `script` is stored and answered), and every request it saw with the number
/// of the connection it came on. It refuses its next `reads_refused` status
/// reads.
struct Daemon {
    held: ModelControlStatusReport,
    script: VecDeque<Write>,
    reads_refused: usize,
    seen: Vec<(usize, Value)>,
}

impl Daemon {
    /// The answer to `request`; `None` ends the connection without one.
    fn answer(&mut self, connection: usize, request: &Value) -> Option<Result<Value, Value>> {
        self.seen.push((connection, request.clone()));
        match request["method"].as_str() {
            Some("GetModelControlStatus") => Some(self.read()),
            Some("UpdateModelControlPolicy") => self.write(&request["params"]),
            Some("ListSessions") => Some(Ok(json!([]))),
            _ => Some(Err(json!({"code": -32601, "message": "Method not found"}))),
        }
    }

    fn read(&mut self) -> Result<Value, Value> {
        if self.reads_refused == 0 {
            return Ok(status_json(&self.held));
        }
        self.reads_refused -= 1;
        Err(json!({"code": -32000, "message": "status store busy"}))
    }

    fn write(&mut self, params: &Value) -> Option<Result<Value, Value>> {
        let how = self.script.pop_front().unwrap_or(Write::Stored);
        if how == Write::Refused {
            return Some(Err(json!({"code": -32000, "message": "store busy"})));
        }
        if how == Write::Lost {
            return None;
        }
        let previous_mode = self.held.mode;
        self.held.mode = serde_json::from_value(params["mode"].clone()).expect("a mode");
        if params["replace_policies"] == json!(true) {
            self.held.policies =
                serde_json::from_value(params["policies"].clone()).expect("a policy list");
        }
        if how == Write::StoredThenLost {
            return None;
        }
        if how == Write::StoredThenNotConfirmed {
            return Some(Err(json!({
                "code": -32602,
                "message": "emergency_stop_unconfirmed: timed out",
                "data": {
                    "code": "emergency_stop_unconfirmed",
                    "detail": "timed out",
                    "targets": [],
                },
            })));
        }
        let report = ModelControlPolicyUpdateReport {
            previous_mode,
            current_mode: self.held.mode,
            updated_at: "2026-12-25T00:00:00Z".to_string(),
            live_applied: true,
            restart_required_fields: Vec::new(),
            interrupted_sessions: Vec::new(),
            requested_invocations: Vec::new(),
            cancelled_invocations: Vec::new(),
            skipped_invocations: Vec::new(),
            skipped_details: Vec::new(),
        };
        Some(Ok(serde_json::to_value(&report).expect("report JSON")))
    }
}

struct Stub {
    daemon: Arc<Mutex<Daemon>>,
    task: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl Stub {
    /// Every request for `method` the stub saw, each with its connection.
    fn seen(&self, method: &str) -> Vec<(usize, Value)> {
        self.daemon
            .lock()
            .expect("daemon")
            .seen
            .iter()
            .filter(|(_, request)| request["method"] == json!(method))
            .cloned()
            .collect()
    }

    fn writes(&self) -> Vec<(usize, Value)> {
        self.seen("UpdateModelControlPolicy")
    }

    fn status_reads(&self) -> Vec<(usize, Value)> {
        self.seen("GetModelControlStatus")
    }

    /// The scope of each budget policy the stub holds, in order.
    fn held_scopes(&self) -> Vec<String> {
        let daemon = self.daemon.lock().expect("daemon");
        daemon
            .held
            .policies
            .iter()
            .map(|policy| policy.scope_id.clone().unwrap_or_else(|| "*".to_string()))
            .collect()
    }

    fn held_mode(&self) -> ModelControlMode {
        self.daemon.lock().expect("daemon").held.mode
    }
}

/// The scope of each policy in the list a write carried.
fn sent_scopes(write: &Value) -> Vec<String> {
    write["params"]["policies"]
        .as_array()
        .expect("a policy list")
        .iter()
        .map(|policy| policy["scope_id"].as_str().unwrap_or("*").to_string())
        .collect()
}

/// A connected one-session app that shows what the stub holds: `held`. The
/// stub serves every connection and treats the writes as `script` says.
async fn app_on_stub(held: ModelControlStatusReport, script: &[Write]) -> (App, Stub) {
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;
    app.poll.authoritative_config_ready = true;
    crate::settings::DaemonFeatureEntry::update_model_control(&mut app.daemon_features, &held);
    app.cached_model_control_status = Some(held.clone());

    let daemon = Arc::new(Mutex::new(Daemon {
        held,
        script: script.iter().copied().collect(),
        reads_refused: 0,
        seen: Vec::new(),
    }));
    let served = daemon.clone();
    let task = tokio::spawn(async move {
        for connection in 0usize.. {
            let (stream, _) = listener.accept().await.expect("client");
            let served = served.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).expect("request JSON");
                    let answer = served.lock().expect("daemon").answer(connection, &request);
                    let Some(answer) = answer else {
                        return;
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
            daemon,
            task,
            _directory: directory,
        },
    )
}

/// One write went out, and after the usage refresh one status read, on a
/// connection that carried no write.
fn assert_one_write_and_one_status_read_of_its_own(stub: &Stub) {
    let writes = stub.writes();
    let reads = stub.status_reads();
    assert_eq!(writes.len(), 1, "the write went out once: {writes:?}");
    assert_eq!(reads.len(), 1, "one status read followed: {reads:?}");
    assert_ne!(
        reads[0].0, writes[0].0,
        "the status read is on a connection of its own"
    );
}

/// The labels of the Budgets rows, as the Settings panel lists them.
fn budget_labels(app: &App) -> Vec<String> {
    crate::model_control_budgets::budget_rows(app)
        .into_iter()
        .map(|(label, _)| label)
        .collect()
}

/// A list the terminal shows and the stub holds: one policy for the provider
/// `first`.
fn one_policy() -> ModelControlStatusReport {
    let mut held = status(ModelControlMode::Normal, Vec::new());
    held.policies = vec![budget_policy(Some("first"))];
    held
}

/// Put the Settings panel on the `Model control mode` row.
fn open_settings_on_the_mode_row(app: &mut App) {
    let focused = app.active_tab().focused_pane;
    let pane = app
        .active_tab_mut()
        .layout
        .find_pane_mut(focused)
        .expect("the focused pane");
    *pane = crate::types::Pane::Settings;
    let row =
        crate::settings_keys::daemon_feature_rows_for_section(app, SettingsSection::ModelControl)
            .iter()
            .position(|(_, index)| app.daemon_features[*index].field == "model_control_mode")
            .expect("the mode row");
    app.settings_state.section = SettingsSection::ModelControl;
    app.settings_state.focus = crate::types::SettingsFocus::Items;
    app.settings_state.selected_index = row;
}

/// Step the selected row once, as `+` does. It sends nothing.
fn press_plus(app: &mut App) {
    let key = KeyEvent::new(KeyCode::Char('+'), KeyModifiers::NONE);
    assert!(crate::settings_keys::handle_settings_key(app, key));
}

/// The Settings panel drawn at 120x40, one string per row.
fn settings_screen(app: &App) -> Vec<String> {
    let (width, height) = (120u16, 40u16);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            crate::ui::settings::render_settings(app, frame, Rect::new(0, 0, width, height));
        })
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

/// The mode the Settings panel draws on its `Model control mode` row: the
/// text between the two arrows of the choice.
fn mode_on_the_row(app: &App) -> String {
    let row = settings_screen(app)
        .into_iter()
        .find(|row| row.contains("Model control mode") && row.contains('◂'))
        .expect("the mode row is on the screen");
    let after_the_left_arrow = row.split('◂').nth(1).expect("the choice");
    let choice = after_the_left_arrow.split('▸').next().expect("the choice");
    choice.trim().to_string()
}

/// The option the live `Model control mode` row stands on.
fn live_mode_option(app: &App) -> String {
    let entry = app
        .daemon_features
        .iter()
        .find(|entry| entry.field == "model_control_mode")
        .expect("the mode entry");
    let DaemonFeatureValue::Cycle { options, current } = &entry.value else {
        panic!("the mode row is a choice");
    };
    options[*current].clone()
}

/// A Settings app with `pause-background` staged on the mode row, on a stub
/// that holds `normal` and treats the write as `how` says.
async fn app_with_a_staged_mode(how: Write) -> (App, Stub) {
    let (mut app, stub) = app_on_stub(status(ModelControlMode::Normal, Vec::new()), &[how]).await;
    open_settings_on_the_mode_row(&mut app);
    press_plus(&mut app);
    assert_eq!(crate::settings_staging::pending_count(&app), 1);
    assert!(stub.writes().is_empty(), "staging sends nothing");
    (app, stub)
}

#[tokio::test]
async fn a_mode_change_whose_answer_is_lost_is_not_called_failed_and_the_status_is_read_again() {
    let (mut app, stub) = app_with_a_staged_mode(Write::StoredThenLost).await;

    apply_pending_settings(&mut app).await;

    assert_eq!(toasts(&app), [MODE_NOT_CONFIRMED]);
    assert_eq!(stub.writes().len(), 1);
    assert_eq!(
        live_mode_option(&app),
        "normal",
        "nothing is taken as applied before the status is read"
    );
    let title = settings_screen(&app).remove(0);
    assert!(title.contains("● 1 pending"), "{title}");

    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();

    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(stub.held_mode(), ModelControlMode::PauseBackground);
    assert_eq!(
        live_mode_option(&app),
        "pause-background",
        "the row shows the mode the daemon stored"
    );
    assert_eq!(
        app.cached_model_control_status.as_ref().map(|s| s.mode),
        Some(ModelControlMode::PauseBackground)
    );
    assert_eq!(
        crate::settings_staging::pending_count(&app),
        0,
        "the staged mode is the live one now"
    );
    assert_eq!(mode_on_the_row(&app), "pause-background");
    assert_eq!(toasts(&app), [MODE_NOT_CONFIRMED]);
}

#[tokio::test]
async fn a_mode_change_lost_before_the_daemon_stored_it_stays_pending_after_the_read() {
    let (mut app, stub) = app_with_a_staged_mode(Write::Lost).await;

    apply_pending_settings(&mut app).await;
    assert_eq!(toasts(&app), [MODE_NOT_CONFIRMED]);
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();

    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(stub.held_mode(), ModelControlMode::Normal);
    assert_eq!(live_mode_option(&app), "normal");
    let title = settings_screen(&app).remove(0);
    assert!(
        title.contains("● 1 pending"),
        "the row is still to be applied: {title}"
    );
}

#[tokio::test]
async fn a_refused_mode_change_keeps_its_words_and_the_status_is_read_again() {
    let (mut app, stub) = app_with_a_staged_mode(Write::Refused).await;

    apply_pending_settings(&mut app).await;

    assert_eq!(
        toasts(&app),
        ["1 of 1 daemon settings were not applied and stay pending: \
             Model control mode: RPC error (-32000): store busy"]
    );
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();

    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(live_mode_option(&app), "normal");
    let title = settings_screen(&app).remove(0);
    assert!(title.contains("● 1 pending"), "{title}");
}

#[tokio::test]
async fn an_accepted_mode_change_is_as_before() {
    let (mut app, stub) = app_with_a_staged_mode(Write::Stored).await;

    apply_pending_settings(&mut app).await;

    assert_eq!(toasts(&app), ["Model control mode: pause-background"]);
    assert_eq!(live_mode_option(&app), "pause-background");
    assert_eq!(crate::settings_staging::pending_count(&app), 0);
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();

    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(mode_on_the_row(&app), "pause-background");
}

#[tokio::test]
async fn a_budget_save_whose_answer_is_lost_is_not_called_failed_and_the_list_is_read_again() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;

    submit_model_budget_policy(&mut app, budget_policy(None), None).await;

    assert_eq!(toasts(&app), [SAVE_NOT_CONFIRMED]);
    assert_eq!(budget_labels(&app), ["provider/first"]);
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();

    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(
        budget_labels(&app),
        ["provider/first", "global/*"],
        "the list shows what the daemon stored"
    );
    assert_eq!(toasts(&app), [SAVE_NOT_CONFIRMED]);
}

#[tokio::test]
async fn a_refused_and_an_accepted_budget_save_keep_their_words_and_the_list_is_read_again() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::Refused]).await;
    submit_model_budget_policy(&mut app, budget_policy(None), None).await;
    assert_eq!(
        toasts(&app),
        ["Failed to save budget policy: RPC error (-32000): store busy"]
    );
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(budget_labels(&app), ["provider/first"]);

    let (mut app, stub) = app_on_stub(one_policy(), &[Write::Stored]).await;
    submit_model_budget_policy(&mut app, budget_policy(None), None).await;
    assert_eq!(toasts(&app), ["Budget policy saved: global/*"]);
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(budget_labels(&app), ["provider/first", "global/*"]);
}

#[tokio::test]
async fn a_budget_delete_whose_answer_is_lost_is_not_called_failed_and_the_list_is_read_again() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;

    delete_the_policy_of_row(&mut app, 0).await;

    assert_eq!(toasts(&app), [DELETE_NOT_CONFIRMED]);
    assert_eq!(budget_labels(&app), ["provider/first"]);
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();

    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(
        budget_labels(&app),
        ["(no budget policies)"],
        "the list shows what the daemon stored"
    );
    assert_eq!(toasts(&app), [DELETE_NOT_CONFIRMED]);
}

#[tokio::test]
async fn a_refused_and_an_accepted_budget_delete_keep_their_words_and_the_list_is_read_again() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::Refused]).await;
    delete_the_policy_of_row(&mut app, 0).await;
    assert_eq!(
        toasts(&app),
        ["Failed to delete budget policy: RPC error (-32000): store busy"]
    );
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(budget_labels(&app), ["provider/first"]);

    let (mut app, stub) = app_on_stub(one_policy(), &[Write::Stored]).await;
    delete_the_policy_of_row(&mut app, 0).await;
    assert_eq!(toasts(&app), ["Deleted budget policy: provider/first"]);
    finish_the_usage_refresh(&mut app).await;
    stub.task.abort();
    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(budget_labels(&app), ["(no budget policies)"]);
}

#[tokio::test]
async fn the_edit_after_a_lost_answer_is_built_from_the_list_read_again() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(toasts(&app), [SAVE_NOT_CONFIRMED]);
    assert_eq!(stub.held_scopes(), ["first", "second"]);
    assert_eq!(
        budget_labels(&app),
        ["provider/first"],
        "the terminal still shows the list from before the lost answer"
    );

    finish_the_usage_refresh(&mut app).await;
    assert_eq!(budget_labels(&app), ["provider/first", "provider/second"]);

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    stub.task.abort();

    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(sent_scopes(&writes[0].1), ["first", "second"]);
    assert_eq!(
        sent_scopes(&writes[1].1),
        ["first", "second", "third"],
        "the next edit carries the policy whose answer was lost"
    );
    assert_eq!(stub.held_scopes(), ["first", "second", "third"]);
    assert_eq!(
        toasts(&app),
        [SAVE_NOT_CONFIRMED, "Budget policy saved: provider/third"]
    );
}

const SAVE_HELD_BACK: &str = "Budget policy save not sent: the budget list is being read again \
     after a change the daemon did not confirm. Repeat the save once the list is read.";
const DELETE_HELD_BACK: &str = "Budget policy delete not sent: the budget list is being read again \
     after a change the daemon did not confirm. Repeat the delete once the list is read.";

/// Wait, applying nothing, until the stub has answered `count` status reads.
async fn the_stub_has_answered_status_reads(stub: &Stub, count: usize) {
    let answered = async {
        while stub.status_reads().len() < count {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), answered)
        .await
        .expect("the status read reached the stub");
}

/// The newest notice.
fn last_toast(app: &App) -> String {
    toasts(app).pop().expect("a notice")
}

#[tokio::test]
async fn a_budget_edit_made_before_the_list_is_read_again_is_not_sent_and_says_so() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;
    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(toasts(&app), [SAVE_NOT_CONFIRMED]);
    assert_eq!(stub.held_scopes(), ["first", "second"]);

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    assert_eq!(toasts(&app), [SAVE_NOT_CONFIRMED, SAVE_HELD_BACK]);
    delete_the_policy_of_row(&mut app, 0).await;
    assert_eq!(last_toast(&app), DELETE_HELD_BACK);
    assert_eq!(stub.writes().len(), 1, "neither edit was sent");
    assert_eq!(stub.held_scopes(), ["first", "second"]);
    assert_eq!(budget_labels(&app), ["provider/first"]);

    finish_the_usage_refresh(&mut app).await;
    assert_eq!(budget_labels(&app), ["provider/first", "provider/second"]);
    assert_eq!(
        stub.status_reads().len(),
        1,
        "the edits held back started no read beside the one that was running"
    );

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(
        sent_scopes(&writes[1].1),
        ["first", "second", "third"],
        "the repeated edit carries the policy whose answer was lost"
    );
    assert_eq!(stub.held_scopes(), ["first", "second", "third"]);
    assert_eq!(last_toast(&app), "Budget policy saved: provider/third");
}

#[tokio::test]
async fn a_read_that_was_running_when_the_answer_was_lost_does_not_end_the_hold() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;
    app.request_usage_stats_refresh();
    the_stub_has_answered_status_reads(&stub, 1).await;

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(toasts(&app), [SAVE_NOT_CONFIRMED]);
    assert_eq!(stub.held_scopes(), ["first", "second"]);

    finish_the_usage_refresh(&mut app).await;
    assert_eq!(
        budget_labels(&app),
        ["provider/first"],
        "the read that was answered before the write brought the list of before it"
    );
    the_stub_has_answered_status_reads(&stub, 2).await;

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    assert_eq!(last_toast(&app), SAVE_HELD_BACK);
    assert_eq!(
        stub.writes().len(),
        1,
        "the hold stands until the read owed is applied"
    );

    finish_the_usage_refresh(&mut app).await;
    assert_eq!(budget_labels(&app), ["provider/first", "provider/second"]);
    assert_eq!(
        stub.status_reads().len(),
        2,
        "the read owed started by itself when the running one ended, once"
    );

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(sent_scopes(&writes[1].1), ["first", "second", "third"]);
}

#[tokio::test]
async fn a_refresh_asked_for_while_one_is_running_starts_once_when_that_one_ends() {
    let (mut app, stub) = app_on_stub(one_policy(), &[]).await;
    for _ in 0..4 {
        app.request_usage_stats_refresh();
    }

    finish_the_usage_refresh(&mut app).await;
    assert!(
        app.bootstrap.usage_refresh_in_flight(),
        "the refresh asked for meanwhile started when the first one ended"
    );
    finish_the_usage_refresh(&mut app).await;
    assert!(!app.bootstrap.usage_refresh_in_flight(), "and no third one");
    stub.task.abort();
    assert_eq!(stub.status_reads().len(), 2);
}

#[tokio::test]
async fn a_refused_budget_edit_holds_nothing_back() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::Refused]).await;
    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(
        toasts(&app),
        ["Failed to save budget policy: RPC error (-32000): store busy"]
    );

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(
        writes.len(),
        2,
        "the next edit went out at once: {writes:?}"
    );
    assert_eq!(sent_scopes(&writes[1].1), ["first", "third"]);
    assert_eq!(last_toast(&app), "Budget policy saved: provider/third");
}

#[tokio::test]
async fn a_status_read_that_fails_leaves_the_hold_and_the_next_one_that_succeeds_ends_it() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;
    stub.daemon.lock().expect("daemon").reads_refused = 1;
    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(toasts(&app), [SAVE_NOT_CONFIRMED]);

    finish_the_usage_refresh(&mut app).await;
    assert_eq!(stub.status_reads().len(), 1);
    assert_eq!(budget_labels(&app), ["provider/first"]);

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    assert_eq!(last_toast(&app), SAVE_HELD_BACK);
    assert_eq!(stub.writes().len(), 1, "the failed read ended nothing");

    finish_the_usage_refresh(&mut app).await;
    assert_eq!(
        stub.status_reads().len(),
        2,
        "the edit held back asked for the read again"
    );
    assert_eq!(budget_labels(&app), ["provider/first", "provider/second"]);

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(sent_scopes(&writes[1].1), ["first", "second", "third"]);
}

#[tokio::test]
async fn a_budget_edit_after_an_unconfirmed_mode_change_waits_and_then_keeps_the_stored_mode() {
    let (mut app, stub) = app_with_a_staged_mode(Write::StoredThenLost).await;
    apply_pending_settings(&mut app).await;
    assert_eq!(toasts(&app), [MODE_NOT_CONFIRMED]);
    assert_eq!(stub.held_mode(), ModelControlMode::PauseBackground);

    submit_model_budget_policy(&mut app, budget_policy(Some("first")), None).await;
    assert_eq!(last_toast(&app), SAVE_HELD_BACK);
    assert_eq!(
        stub.writes().len(),
        1,
        "a budget edit carries the mode the terminal holds, so it waits too"
    );

    finish_the_usage_refresh(&mut app).await;
    submit_model_budget_policy(&mut app, budget_policy(Some("first")), None).await;
    stub.task.abort();
    assert_eq!(stub.writes().len(), 2);
    assert_eq!(stub.held_scopes(), ["first"]);
    assert_eq!(
        stub.held_mode(),
        ModelControlMode::PauseBackground,
        "the edit did not write the mode of before the lost answer back"
    );
}

#[tokio::test]
async fn an_edit_right_after_an_accepted_one_is_built_from_the_list_the_daemon_stored() {
    let (mut app, stub) = app_on_stub(one_policy(), &[]).await;
    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(toasts(&app), ["Budget policy saved: provider/second"]);
    assert_eq!(
        budget_labels(&app),
        ["provider/first", "provider/second"],
        "the list shows the accepted policy before the status is read again"
    );

    delete_the_policy_of_row(&mut app, 0).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(
        sent_scopes(&writes[1].1),
        ["second"],
        "the delete did not write the policy accepted a moment before away"
    );
    assert_eq!(stub.held_scopes(), ["second"]);
    let deleted = last_toast(&app);
    assert!(
        deleted.ends_with("Deleted budget policy: provider/first"),
        "{deleted}"
    );
}

const SAVE_HELD_BACK_WITH_NO_DAEMON: &str = "Budget policy save not sent: the budget list must be \
     read again after a change the daemon did not confirm, and the daemon is not connected. \
     Repeat the save once the list is read.";

#[tokio::test]
async fn with_no_daemon_the_hold_stays_and_each_edit_held_back_says_so() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;
    stub.daemon.lock().expect("daemon").reads_refused = 1;
    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    finish_the_usage_refresh(&mut app).await;
    assert_eq!(stub.status_reads().len(), 1, "the one read failed");

    app.poll.connected = false;
    for _ in 0..2 {
        submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
        let notice = last_toast(&app);
        assert!(notice.ends_with(SAVE_HELD_BACK_WITH_NO_DAEMON), "{notice}");
    }
    assert_eq!(stub.writes().len(), 1, "no edit goes out");
    assert!(
        !app.bootstrap.usage_refresh_in_flight(),
        "and no read starts without the daemon"
    );

    app.poll.connected = true;
    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    assert_eq!(last_toast(&app), SAVE_HELD_BACK);
    finish_the_usage_refresh(&mut app).await;
    assert_eq!(budget_labels(&app), ["provider/first", "provider/second"]);

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(sent_scopes(&writes[1].1), ["first", "second", "third"]);
}

/// The mode a write carried.
fn sent_mode(write: &Value) -> ModelControlMode {
    serde_json::from_value(write["params"]["mode"].clone()).expect("a mode")
}

/// The scope and the token limit of each policy in the list a write carried.
fn sent_limits(write: &Value) -> Vec<(String, Option<u64>)> {
    write["params"]["policies"]
        .as_array()
        .expect("a policy list")
        .iter()
        .map(|policy| {
            (
                policy["scope_id"].as_str().unwrap_or("*").to_string(),
                policy["max_total_tokens"].as_u64(),
            )
        })
        .collect()
}

/// The scope and the token limit of each policy the stub holds.
fn held_limits(stub: &Stub) -> Vec<(String, Option<u64>)> {
    let daemon = stub.daemon.lock().expect("daemon");
    daemon
        .held
        .policies
        .iter()
        .map(|policy| {
            (
                policy.scope_id.clone().unwrap_or_else(|| "*".to_string()),
                policy.max_total_tokens,
            )
        })
        .collect()
}

fn limit(provider: &str, tokens: u64) -> (String, Option<u64>) {
    (provider.to_string(), Some(tokens))
}

/// A policy for the provider `provider` that allows `tokens` tokens.
fn limited(provider: &str, tokens: u64) -> rsi_common::model_control::ModelBudgetPolicy {
    let mut policy = budget_policy(Some(provider));
    policy.max_total_tokens = Some(tokens);
    policy
}

/// A status in the normal mode with `policies` as its budget list.
fn holding(policies: &[rsi_common::model_control::ModelBudgetPolicy]) -> ModelControlStatusReport {
    let mut held = status(ModelControlMode::Normal, Vec::new());
    held.policies = policies.to_vec();
    held
}

/// The stub's list becomes `policies`, as an edit from elsewhere makes it,
/// and the terminal reads the status again and shows it.
async fn the_list_is_read_again_as(
    app: &mut App,
    stub: &Stub,
    policies: &[rsi_common::model_control::ModelBudgetPolicy],
) {
    while app.bootstrap.usage_refresh_in_flight() {
        finish_the_usage_refresh(app).await;
    }
    stub.daemon.lock().expect("daemon").held.policies = policies.to_vec();
    app.request_usage_stats_refresh();
    finish_the_usage_refresh(app).await;
}

#[tokio::test]
async fn a_status_read_that_started_before_an_accepted_save_does_not_put_the_older_list_back() {
    let (mut app, stub) = app_on_stub(one_policy(), &[]).await;
    app.request_usage_stats_refresh();
    the_stub_has_answered_status_reads(&stub, 1).await;

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(toasts(&app), ["Budget policy saved: provider/second"]);
    assert_eq!(budget_labels(&app), ["provider/first", "provider/second"]);

    // The read that was answered before the save reports now.
    finish_the_usage_refresh(&mut app).await;
    assert_eq!(
        budget_labels(&app),
        ["provider/first", "provider/second"],
        "the read that started before the save did not put the list of before it back"
    );

    submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "no edit was held back: {writes:?}");
    assert_eq!(
        sent_scopes(&writes[1].1),
        ["first", "second", "third"],
        "the next edit still has the policy saved before the older read arrived"
    );

    // The read each save asked for starts when the one before it has
    // reported; the last of them is applied.
    while app.bootstrap.usage_refresh_in_flight() {
        finish_the_usage_refresh(&mut app).await;
    }
    stub.task.abort();
    assert_eq!(
        budget_labels(&app),
        ["provider/first", "provider/second", "provider/third"]
    );
    assert_eq!(stub.held_scopes(), ["first", "second", "third"]);
}

const SAVE_NOT_AS_SHOWN: &str = "Budget policy save not sent: the policy provider/second changed \
     or is gone since the form was opened. The Budgets list shows the current policies.";
const DELETE_NOT_AS_SHOWN: &str = "Budget policy delete not sent: the policy provider/second \
     changed or is gone since it was selected. The Budgets list shows the current policies.";

#[tokio::test]
async fn a_save_whose_policy_is_gone_or_changed_since_the_form_was_opened_is_not_sent() {
    let (first, second) = (limited("first", 100), limited("second", 200));
    let shown = [first.clone(), second.clone()];
    let read_again = [
        // The policy of the second row is gone.
        vec![first.clone()],
        // It is there with another limit, set from elsewhere.
        vec![first.clone(), limited("second", 999)],
        // It is gone and another policy stands on its row.
        vec![first.clone(), limited("other", 200)],
    ];
    for now in read_again {
        let (mut app, stub) = app_on_stub(holding(&shown), &[]).await;
        // The form was opened on the second row; then the list was read again.
        the_list_is_read_again_as(&mut app, &stub, &now).await;
        let labels = budget_labels(&app);

        submit_model_budget_policy(&mut app, limited("second", 250), Some(second.clone())).await;
        stub.task.abort();

        assert_eq!(toasts(&app), [SAVE_NOT_AS_SHOWN], "{labels:?}");
        assert!(stub.writes().is_empty(), "nothing was sent: {labels:?}");
        assert_eq!(budget_labels(&app), labels, "the list is the one read last");
    }
}

#[tokio::test]
async fn a_delete_whose_policy_is_gone_or_changed_since_it_was_selected_is_not_sent() {
    let (first, second) = (limited("first", 100), limited("second", 200));
    let shown = [first.clone(), second.clone()];
    let read_again = [
        vec![first.clone()],
        vec![first.clone(), limited("second", 999)],
        vec![first.clone(), limited("other", 200)],
    ];
    for now in read_again {
        let (mut app, stub) = app_on_stub(holding(&shown), &[]).await;
        the_list_is_read_again_as(&mut app, &stub, &now).await;
        let labels = budget_labels(&app);

        delete_model_budget_policy(&mut app, second.clone()).await;
        stub.task.abort();

        assert_eq!(toasts(&app), [DELETE_NOT_AS_SHOWN], "{labels:?}");
        assert!(stub.writes().is_empty(), "nothing was sent: {labels:?}");
        assert_eq!(budget_labels(&app), labels, "the list is the one read last");
    }
}

#[tokio::test]
async fn a_save_and_a_delete_find_their_policy_in_a_list_whose_rows_moved() {
    let (first, second, third) = (
        limited("first", 100),
        limited("second", 200),
        limited("third", 300),
    );
    let shown = [first.clone(), second.clone(), third.clone()];
    // The first row is gone: the second policy stands on the first row now.
    let moved = [second.clone(), third.clone()];

    let (mut app, stub) = app_on_stub(holding(&shown), &[]).await;
    the_list_is_read_again_as(&mut app, &stub, &moved).await;
    submit_model_budget_policy(&mut app, limited("second", 250), Some(second.clone())).await;
    stub.task.abort();
    assert_eq!(last_toast(&app), "Budget policy saved: provider/second");
    let writes = stub.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        sent_limits(&writes[0].1),
        [limit("second", 250), limit("third", 300)],
        "the save replaced the policy the form was opened on, not the one on its old row"
    );
    assert_eq!(
        held_limits(&stub),
        [limit("second", 250), limit("third", 300)]
    );

    let (mut app, stub) = app_on_stub(holding(&shown), &[]).await;
    the_list_is_read_again_as(&mut app, &stub, &moved).await;
    delete_model_budget_policy(&mut app, second.clone()).await;
    stub.task.abort();
    assert_eq!(last_toast(&app), "Deleted budget policy: provider/second");
    let writes = stub.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        sent_limits(&writes[0].1),
        [limit("third", 300)],
        "the delete removed the policy of the row that was selected, not the one on its old row"
    );

    // A new policy has no policy to find: it is added, as before.
    let (mut app, stub) = app_on_stub(holding(&shown), &[]).await;
    the_list_is_read_again_as(&mut app, &stub, &moved).await;
    submit_model_budget_policy(&mut app, limited("fourth", 400), None).await;
    stub.task.abort();
    assert_eq!(last_toast(&app), "Budget policy saved: provider/fourth");
    assert_eq!(
        sent_limits(&stub.writes()[0].1),
        [
            limit("second", 200),
            limit("third", 300),
            limit("fourth", 400)
        ]
    );
}

#[tokio::test]
async fn the_edit_form_saves_the_policy_it_was_opened_on_after_the_rows_moved() {
    let (first, second) = (limited("first", 100), limited("second", 200));
    let (mut app, stub) = app_on_stub(holding(&[first, second.clone()]), &[]).await;

    // The form is opened on the second row. While it is open the list is read
    // again without the first policy, so the form's policy is on the first row.
    crate::overlay::open_budget_policy_form(&mut app, Some((1, &second)));
    the_list_is_read_again_as(&mut app, &stub, &[second]).await;
    assert_eq!(budget_labels(&app), ["provider/second"]);

    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    crate::event::step_once(&mut app, enter).await;
    for action in std::mem::take(&mut app.pending_lc_actions) {
        let action = editor_types::Action::Application(action);
        crate::action_handler::dispatch_action(&mut app, action).await;
    }
    stub.task.abort();

    assert_eq!(last_toast(&app), "Budget policy saved: provider/second");
    let writes = stub.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        sent_limits(&writes[0].1),
        [limit("second", 200)],
        "the form's save took the place of its own policy and added no second one"
    );
}

const SAVE_BEFORE_ANY_READ: &str = "Budget policy save not sent: the budget list has not been read \
     from the daemon yet. Repeat the save once the list is read.";
const DELETE_BEFORE_ANY_READ: &str = "Budget policy delete not sent: the budget list has not been \
     read from the daemon yet. Repeat the delete once the list is read.";

#[tokio::test]
async fn a_budget_edit_before_any_status_was_read_is_not_sent_and_starts_the_read() {
    let (mut app, stub) = app_on_stub(one_policy(), &[]).await;
    app.cached_model_control_status = None;

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(toasts(&app), [SAVE_BEFORE_ANY_READ]);
    delete_model_budget_policy(&mut app, budget_policy(Some("first"))).await;
    assert_eq!(last_toast(&app), DELETE_BEFORE_ANY_READ);
    assert!(
        stub.writes().is_empty(),
        "an edit built from no list would have replaced the daemon's list and its mode"
    );

    finish_the_usage_refresh(&mut app).await;
    assert_eq!(stub.status_reads().len(), 1, "the edits asked for one read");
    assert_eq!(budget_labels(&app), ["provider/first"]);

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(sent_scopes(&writes[0].1), ["first", "second"]);
}

#[tokio::test]
async fn a_budget_save_right_after_an_accepted_emergency_stop_carries_the_stop() {
    let (mut app, stub) = app_on_stub(one_policy(), &[]).await;
    open_settings_on_the_mode_row(&mut app);

    emergency_stop_all(&mut app).await;
    assert_eq!(
        toasts(&app),
        ["Emergency stop applied: 0 cancelled, 0 interrupted"]
    );
    assert_eq!(
        mode_on_the_row(&app),
        "stop-all",
        "the stop is the mode shown before the status is read again"
    );

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "the save was not held back: {writes:?}");
    assert_eq!(sent_mode(&writes[1].1), ModelControlMode::StopAll);
    assert_eq!(sent_scopes(&writes[1].1), ["first", "second"]);
    assert_eq!(
        stub.held_mode(),
        ModelControlMode::StopAll,
        "the save did not take the stop back"
    );
}

#[tokio::test]
async fn a_status_read_that_started_before_a_stop_or_a_mode_change_does_not_put_the_mode_back() {
    // An emergency stop.
    let (mut app, stub) = app_on_stub(one_policy(), &[]).await;
    open_settings_on_the_mode_row(&mut app);
    app.request_usage_stats_refresh();
    the_stub_has_answered_status_reads(&stub, 1).await;
    emergency_stop_all(&mut app).await;
    // The read that was answered with the normal mode reports now.
    finish_the_usage_refresh(&mut app).await;
    assert_eq!(mode_on_the_row(&app), "stop-all");
    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(sent_mode(&writes[1].1), ModelControlMode::StopAll);
    assert_eq!(stub.held_mode(), ModelControlMode::StopAll);

    // A mode change applied from Settings.
    let (mut app, stub) = app_with_a_staged_mode(Write::Stored).await;
    app.request_usage_stats_refresh();
    the_stub_has_answered_status_reads(&stub, 1).await;
    apply_pending_settings(&mut app).await;
    finish_the_usage_refresh(&mut app).await;
    assert_eq!(mode_on_the_row(&app), "pause-background");
    submit_model_budget_policy(&mut app, budget_policy(Some("first")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(sent_mode(&writes[1].1), ModelControlMode::PauseBackground);
    assert_eq!(stub.held_mode(), ModelControlMode::PauseBackground);
}

#[tokio::test]
async fn after_a_stop_the_daemon_did_not_confirm_a_budget_edit_waits_for_the_status_read() {
    // The stop's own read back is answered, then refused.
    for (reads_refused, read_back) in [
        (
            0,
            "Policy mode read back: stop-all; active invocations listed: 0",
        ),
        (
            1,
            "Policy mode could not be read back: RPC error (-32000): status store busy",
        ),
    ] {
        let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenNotConfirmed]).await;
        stub.daemon.lock().expect("daemon").reads_refused = reads_refused;

        emergency_stop_all(&mut app).await;
        let report = last_toast(&app);
        assert_eq!(
            report.lines().collect::<Vec<_>>(),
            [
                "Emergency stop NOT confirmed: timed out",
                "Process exits: the daemon's answer names no readable target",
                read_back,
            ]
        );
        assert_eq!(stub.held_mode(), ModelControlMode::StopAll);

        submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
        assert_eq!(last_toast(&app), SAVE_HELD_BACK, "{read_back}");
        assert_eq!(stub.writes().len(), 1, "the save was not sent: {read_back}");

        finish_the_usage_refresh(&mut app).await;
        submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
        stub.task.abort();
        let writes = stub.writes();
        assert_eq!(writes.len(), 2, "{read_back}: {writes:?}");
        assert_eq!(sent_mode(&writes[1].1), ModelControlMode::StopAll);
        assert_eq!(
            stub.held_mode(),
            ModelControlMode::StopAll,
            "{read_back}: the save did not take the stop back"
        );
    }
}

#[tokio::test]
async fn after_an_emergency_stop_whose_answer_is_lost_a_budget_edit_waits_for_the_status_read() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;

    emergency_stop_all(&mut app).await;
    assert_eq!(
        toasts(&app),
        ["Failed to apply emergency stop: Connection closed by daemon"]
    );
    assert_eq!(stub.held_mode(), ModelControlMode::StopAll);

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    assert_eq!(last_toast(&app), SAVE_HELD_BACK);
    assert_eq!(stub.writes().len(), 1, "the save was not sent");

    finish_the_usage_refresh(&mut app).await;
    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(sent_mode(&writes[1].1), ModelControlMode::StopAll);
    assert_eq!(stub.held_mode(), ModelControlMode::StopAll);
}

#[tokio::test]
async fn a_budget_save_right_after_an_accepted_mode_change_carries_the_mode() {
    let (mut app, stub) = app_on_stub(one_policy(), &[]).await;
    open_settings_on_the_mode_row(&mut app);
    press_plus(&mut app);
    assert_eq!(crate::settings_staging::pending_count(&app), 1);

    apply_pending_settings(&mut app).await;
    assert_eq!(toasts(&app), ["Model control mode: pause-background"]);
    assert_eq!(crate::settings_staging::pending_count(&app), 0);
    assert_eq!(
        mode_on_the_row(&app),
        "pause-background",
        "the mode is shown before the status is read again"
    );

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "the save was not held back: {writes:?}");
    assert_eq!(sent_mode(&writes[0].1), ModelControlMode::PauseBackground);
    assert_eq!(sent_mode(&writes[1].1), ModelControlMode::PauseBackground);
    assert_eq!(sent_scopes(&writes[1].1), ["first", "second"]);
    assert_eq!(
        stub.held_mode(),
        ModelControlMode::PauseBackground,
        "the save did not take the mode change back"
    );
    let saved = last_toast(&app);
    assert!(
        saved.ends_with("Budget policy saved: provider/second"),
        "{saved}"
    );
}

#[tokio::test]
async fn a_mode_change_the_daemon_refuses_holds_no_budget_edit_back() {
    let (mut app, stub) = app_on_stub(one_policy(), &[Write::Refused]).await;
    open_settings_on_the_mode_row(&mut app);
    press_plus(&mut app);

    apply_pending_settings(&mut app).await;
    assert_eq!(
        toasts(&app),
        ["1 of 1 daemon settings were not applied and stay pending: \
             Model control mode: RPC error (-32000): store busy"]
    );
    assert_eq!(live_mode_option(&app), "normal");
    let title = settings_screen(&app).remove(0);
    assert!(title.contains("● 1 pending"), "{title}");

    submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
    stub.task.abort();
    let writes = stub.writes();
    assert_eq!(writes.len(), 2, "the save went out at once: {writes:?}");
    assert_eq!(sent_mode(&writes[1].1), ModelControlMode::Normal);
    assert_eq!(sent_scopes(&writes[1].1), ["first", "second"]);
    assert_eq!(last_toast(&app), "Budget policy saved: provider/second");
}

/// A reconnect's snapshot starts, with a status read of its own: the status
/// was asked for while the daemon was away, so the snapshot brings it. The
/// stub answers the snapshot's session list with no session.
fn a_reconnects_snapshot_starts_with_a_status_read(app: &mut App) {
    app.poll.connected = false;
    app.request_usage_stats_refresh();
    assert!(
        !app.bootstrap.usage_refresh_in_flight(),
        "no read starts without the daemon"
    );
    app.poll.connected = true;
    app.start_the_snapshot_of_a_reconnect();
}

/// Receive and apply the bootstrap's events, as the event loop does, until
/// the status read of the reconnect's snapshot has reported. A snapshot that
/// ends with no status read of its own fails here at once, and says so.
async fn finish_the_snapshots_status_read(app: &mut App) {
    use crate::app::bootstrap::BootstrapEvent;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), app.bootstrap.recv())
            .await
            .expect("the snapshot's status read reports")
            .expect("the bootstrap channel is open");
        if let BootstrapEvent::SessionSnapshot {
            result: Err(error), ..
        } = &event
        {
            panic!("the snapshot's session list failed, so it read no status: {error}");
        }
        assert!(
            !matches!(event, BootstrapEvent::SnapshotFinished { .. }),
            "the snapshot finished and read no status: it was started with no status read of \
             its own"
        );
        let reported = matches!(event, BootstrapEvent::SnapshotUsageStatus { .. });
        app.apply_bootstrap_event(event);
        if reported {
            return;
        }
    }
}

#[tokio::test]
async fn the_status_read_of_a_reconnects_snapshot_that_started_before_a_stop_is_not_applied() {
    // With the stop's own refresh started, and with none: the stop came back
    // while the terminal took the daemon for away.
    for the_stops_own_refresh_starts in [true, false] {
        let (mut app, stub) = app_on_stub(one_policy(), &[]).await;
        open_settings_on_the_mode_row(&mut app);
        a_reconnects_snapshot_starts_with_a_status_read(&mut app);
        the_stub_has_answered_status_reads(&stub, 1).await;

        app.poll.connected = the_stops_own_refresh_starts;
        emergency_stop_all(&mut app).await;
        app.poll.connected = true;
        assert_eq!(
            last_toast(&app),
            "Emergency stop applied: 0 cancelled, 0 interrupted"
        );
        assert_eq!(mode_on_the_row(&app), "stop-all");

        finish_the_snapshots_status_read(&mut app).await;
        assert_eq!(
            mode_on_the_row(&app),
            "stop-all",
            "the snapshot's read was answered with the normal mode before the stop \
             (the stop's own refresh starts: {the_stops_own_refresh_starts})"
        );
        assert_eq!(budget_labels(&app), ["provider/first"]);

        submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
        stub.task.abort();
        let writes = stub.writes();
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert_eq!(sent_mode(&writes[1].1), ModelControlMode::StopAll);
        assert_eq!(sent_scopes(&writes[1].1), ["first", "second"]);
        assert_eq!(
            stub.held_mode(),
            ModelControlMode::StopAll,
            "the save did not take the stop back"
        );
    }
}

#[tokio::test]
async fn the_status_read_of_a_reconnects_snapshot_that_started_after_a_lost_answer_ends_the_hold() {
    // First with nothing done while the daemon is away: the read that is
    // owed is then the one reason the snapshot has to read the status. Then
    // with an edit held back meanwhile, which asks for a usage refresh too.
    for an_edit_is_held_back_meanwhile in [false, true] {
        let (mut app, stub) = app_on_stub(one_policy(), &[Write::StoredThenLost]).await;
        stub.daemon.lock().expect("daemon").reads_refused = 1;
        submit_model_budget_policy(&mut app, budget_policy(Some("second")), None).await;
        assert_eq!(toasts(&app), [SAVE_NOT_CONFIRMED]);
        finish_the_usage_refresh(&mut app).await;
        assert_eq!(stub.status_reads().len(), 1, "the one read failed");
        assert!(
            app.bootstrap.status_read_owed(),
            "the failed read ended nothing: a status read is still owed"
        );
        assert!(
            !app.bootstrap.usage_refresh_asked_for(),
            "the one refresh that was asked for has started and reported"
        );
        assert!(
            !app.bootstrap.usage_refresh_in_flight(),
            "no read is running"
        );

        app.poll.connected = false;
        if an_edit_is_held_back_meanwhile {
            submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
            let notice = last_toast(&app);
            assert!(notice.ends_with(SAVE_HELD_BACK_WITH_NO_DAEMON), "{notice}");
            assert!(
                app.bootstrap.usage_refresh_asked_for(),
                "the edit held back asked for a usage refresh"
            );
        }
        if !an_edit_is_held_back_meanwhile {
            assert_eq!(
                toasts(&app),
                [SAVE_NOT_CONFIRMED],
                "nothing was done while the daemon was away"
            );
        }
        assert_eq!(
            app.bootstrap.usage_refresh_asked_for(),
            an_edit_is_held_back_meanwhile,
            "a usage refresh is asked for only when an edit was held back"
        );
        assert!(app.bootstrap.status_read_owed());
        assert!(
            !app.bootstrap.usage_refresh_in_flight(),
            "no read starts without the daemon"
        );
        assert_eq!(stub.writes().len(), 1, "nothing was sent meanwhile");
        assert_eq!(stub.status_reads().len(), 1, "and nothing was read");
        assert_eq!(budget_labels(&app), ["provider/first"]);

        // The daemon is back: the snapshot of the reconnect reads the status.
        app.poll.connected = true;
        app.start_the_snapshot_of_a_reconnect();
        finish_the_snapshots_status_read(&mut app).await;
        assert_eq!(
            budget_labels(&app),
            ["provider/first", "provider/second"],
            "the snapshot's read started after the lost answer and is applied \
             (an edit was held back meanwhile: {an_edit_is_held_back_meanwhile})"
        );
        assert_eq!(
            stub.status_reads().len(),
            2,
            "the failed read and the snapshot's"
        );
        assert!(
            !app.bootstrap.status_read_owed(),
            "the snapshot's read ended what was owed"
        );

        submit_model_budget_policy(&mut app, budget_policy(Some("third")), None).await;
        stub.task.abort();
        let writes = stub.writes();
        assert_eq!(writes.len(), 2, "the hold has ended: {writes:?}");
        assert_eq!(sent_scopes(&writes[1].1), ["first", "second", "third"]);
        let saved = last_toast(&app);
        assert!(
            saved.ends_with("Budget policy saved: provider/third"),
            "{saved}"
        );
    }
}

#[tokio::test]
async fn budget_form_enter_sends_typed_replacement_and_applies_reply_immediately() {
    use KeyCode::{Char, Enter, Tab};
    let (app, stub) = app_on_stub(status(ModelControlMode::Normal, vec![]), &[Write::Stored]).await;
    let mut app = Box::new(app);
    crate::overlay::open_budget_policy_form(&mut app, None);
    // Enter alone must dispatch, without a later Settings key or push event.
    for code in [Tab, Tab, Tab, Tab, Tab, Char('0'), Enter] {
        crate::event::step_once(&mut app, KeyEvent::new(code, KeyModifiers::NONE)).await;
    }
    let writes = stub.writes();
    assert_eq!(writes.len(), 1, "pending: {:?}", app.pending_lc_actions);
    let policy: rsi_common::model_control::ModelBudgetPolicy = serde_json::from_value(
        json!({"scope_kind":"global","scope_id":"global","max_concurrency":0}),
    )
    .unwrap();
    assert_eq!(
        writes[0].1["params"],
        json!({
            "mode":"normal","interrupt_active":false,"replace_policies":true,"policies":[policy]
        })
    );
    assert_eq!(last_toast(&app), "Budget policy saved: global/global");
    finish_the_usage_refresh(&mut app).await;
    assert_one_write_and_one_status_read_of_its_own(&stub);
    assert_eq!(
        app.cached_model_control_status.as_ref().unwrap().policies,
        [policy]
    );
    stub.task.abort();
}
