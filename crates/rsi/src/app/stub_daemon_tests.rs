use std::collections::BTreeSet;
use std::time::Duration;

use super::App;
use super::bootstrap::BootstrapEvent;
use crate::client::ClientError;
use crate::stub_daemon::{SERVED_METHODS, StubDaemon, StubFixtures};
use crate::types::{Pane, PaneId, SplitNode, Tab};
use rsi_common::rpc::{INVALID_PARAMS, METHOD_NOT_FOUND};

const STARTUP_LIMIT: Duration = Duration::from_secs(15);
const QUIET_PERIOD: Duration = Duration::from_millis(400);

fn app_for(stub: &StubDaemon) -> App {
    let mut app = App::new(stub.client());
    let pane_id = PaneId(0);
    app.tabs = vec![Tab {
        name: "[1]".to_string(),
        session_list_state: Tab::default_session_list_state(),
        layout: SplitNode::Leaf {
            pane: Pane::SessionList {
                selected_index: 0,
                selected_session: None,
                scroll_offset: 0,
                active_zone: Default::default(),
                archive_selected_index: 0,
                jobs_selected_index: 0,
            },
            id: pane_id,
        },
        focused_pane: pane_id,
        project_id: None,
        detail_split_offset: 0,
        layout_x_offset_adj: 0,
        session_list_width_pct: 0,
        descent_path: Vec::new(),
        bottom_focus_target: crate::types::BottomZone::Off,
        mini_dag_focus: None,
    }];
    app.active_tab = 0;
    app.next_pane_id = 1;
    app
}

async fn drain_actions(app: &mut App) {
    let deferred = std::mem::take(&mut app.pending_lc_actions);
    for action in deferred {
        crate::action_handler::dispatch_lc_action(app, action).await;
    }
}

async fn start_up(app: &mut App) {
    app.start_bootstrap();
    let deadline = tokio::time::Instant::now() + STARTUP_LIMIT;
    loop {
        let event = tokio::time::timeout_at(deadline, app.bootstrap.recv())
            .await
            .unwrap_or_else(|_| panic!("start-up did not finish within {STARTUP_LIMIT:?}"))
            .unwrap_or_else(|| panic!("the bootstrap channel closed"));
        let finished = matches!(event, BootstrapEvent::SnapshotFinished { .. });
        app.apply_bootstrap_event(event);
        drain_actions(app).await;
        if finished {
            break;
        }
    }
    while let Ok(Some(event)) = tokio::time::timeout(QUIET_PERIOD, app.bootstrap.recv()).await {
        app.apply_bootstrap_event(event);
        drain_actions(app).await;
    }
}

fn assert_started_with_sessions(app: &App) {
    assert!(app.poll.connected, "the terminal is connected");
    assert!(
        app.authoritative_config_ready(),
        "the config is authoritative"
    );
    assert!(
        app.poll.sessions_authoritative,
        "the session snapshot applied"
    );
    let titles: BTreeSet<String> = app
        .sessions
        .values()
        .filter_map(|state| state.session.title.clone())
        .collect();
    assert!(titles.contains("Stub session alpha"), "{titles:?}");
    assert!(titles.contains("Stub session beta"), "{titles:?}");
}

fn render_text(app: &mut App, width: u16, height: u16) -> String {
    let _pinned = crate::ui::theme::pin_theme_state();
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal =
        ratatui::Terminal::new(backend).unwrap_or_else(|error| panic!("test terminal: {error}"));
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .unwrap_or_else(|error| panic!("draw: {error}"));
    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|row| {
            (0..width)
                .map(|column| buffer[(column, row)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn string_keys(value: &serde_json::Value) -> BTreeSet<String> {
    value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn the_stub_refuses_every_method_outside_the_seed_list_with_method_not_found() {
    let stub = StubDaemon::start().await;
    let mut client = stub.client();
    client
        .connect()
        .await
        .unwrap_or_else(|error| panic!("connect: {error}"));

    let outside: [(&str, Result<(), ClientError>); 3] = [
        (
            "GetFleetOverview",
            client.get_fleet_overview().await.map(drop),
        ),
        ("MemoryStatus", client.memory_status().await.map(drop)),
        (
            "GetOperatorRestart",
            client.get_operator_restart().await.map(drop),
        ),
    ];
    for (method, result) in outside {
        match result {
            Err(ClientError::Rpc { code, message, .. }) => {
                assert_eq!(code, METHOD_NOT_FOUND, "{method}");
                assert!(message.contains(method), "{message}");
            }
            other => panic!("{method} should be refused, got {other:?}"),
        }
    }
    assert!(client.get_daemon_capabilities().await.is_ok());
    assert!(
        client.get_session(uuid::Uuid::new_v4()).await.is_err(),
        "an unknown session is refused, not invented"
    );
    let refused = stub.refused_methods_called();
    assert_eq!(refused.get("GetFleetOverview"), Some(&1));
    assert_eq!(refused.get("MemoryStatus"), Some(&1));
    assert_eq!(refused.get("GetOperatorRestart"), Some(&1));
    assert!(
        refused
            .keys()
            .all(|method| { !SERVED_METHODS.contains(&method.as_str()) || method == "GetSession" }),
        "only outside methods and the unknown-session read are refused: {refused:?}"
    );
}

#[tokio::test]
async fn the_stub_serves_a_session_and_its_conversation_to_the_client() {
    let stub = StubDaemon::start().await;
    let alpha = stub
        .sessions()
        .into_iter()
        .find(|session| session.title.as_deref() == Some("Stub session alpha"))
        .unwrap_or_else(|| panic!("fixture session"));
    let mut client = stub.client();
    client
        .connect()
        .await
        .unwrap_or_else(|error| panic!("connect: {error}"));

    let session = client
        .get_session(alpha.id)
        .await
        .unwrap_or_else(|error| panic!("GetSession: {error}"));
    assert_eq!(session.id, alpha.id);
    let all = client
        .get_conversation(alpha.id, None)
        .await
        .unwrap_or_else(|error| panic!("GetConversation: {error}"));
    assert_eq!(all.len(), 2);
    let tail = client
        .get_conversation(alpha.id, Some(1))
        .await
        .unwrap_or_else(|error| panic!("GetConversation since: {error}"));
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].sequence, 2);
}

#[tokio::test]
async fn start_up_completes_when_every_call_outside_the_seed_list_is_refused() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    assert_started_with_sessions(&app);
    let refused: BTreeSet<String> = stub.refused_methods_called().into_keys().collect();
    let expected: BTreeSet<String> = ["ListCustomProviders", "ListSessionChildren"]
        .iter()
        .map(|method| (*method).to_string())
        .collect();
    assert_eq!(
        refused, expected,
        "the only start-up calls outside the seed list are the custom provider list and the root hierarchy read"
    );
    for method in [
        "GetDaemonCapabilities",
        "GetDaemonInfo",
        "GetHealthStatus",
        "GetDaemonConfig",
    ] {
        assert!(stub.call_count(method) >= 1, "handshake step {method}");
    }
    for method in ["ListSessions", "ListProjects", "ListLabels"] {
        assert!(stub.call_count(method) >= 1, "snapshot step {method}");
    }
}

#[tokio::test]
async fn start_up_completes_when_update_daemon_config_refuses_a_field() {
    let stub = StubDaemon::start().await;
    stub.refuse_config_field("session_summary_model", INVALID_PARAMS);
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    assert_started_with_sessions(&app);
    let fields: BTreeSet<String> = stub
        .calls_to("UpdateDaemonConfig")
        .iter()
        .filter_map(|call| call.params["field"].as_str().map(str::to_string))
        .collect();
    assert!(
        fields.contains("session_summary_model"),
        "the refused field was sent: {fields:?}"
    );
    assert!(
        fields.len() >= 2,
        "the writes after the refused field still ran: {fields:?}"
    );
}

#[tokio::test]
async fn start_up_completes_when_update_daemon_config_refuses_every_field() {
    for code in [METHOD_NOT_FOUND, INVALID_PARAMS] {
        let stub = StubDaemon::start().await;
        stub.refuse_all_config_fields(code);
        let mut app = app_for(&stub);
        start_up(&mut app).await;

        assert_started_with_sessions(&app);
        assert!(
            stub.call_count("UpdateDaemonConfig") >= 1,
            "the writes were attempted (code {code})"
        );
        assert!(
            app.bootstrap.sessions == super::bootstrap::BootstrapComponentState::Ready,
            "no start-up step was left pending (code {code})"
        );
    }
}

#[tokio::test]
async fn a_capability_the_daemon_does_not_advertise_is_not_used() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    assert!(!app.poll.push_supported, "no push capability advertised");
    assert!(
        app.notification_stream.is_none(),
        "no push stream was opened"
    );
    assert!(
        !app.poll.memory_search_supported,
        "no memory capability advertised"
    );
    assert_eq!(
        stub.call_count("Subscribe"),
        0,
        "no push-stream connection attempt"
    );
    let memory_calls: Vec<String> = stub
        .methods_called()
        .into_keys()
        .filter(|method| method.contains("Memory") || method == "QueryMemory")
        .collect();
    assert!(memory_calls.is_empty(), "no memory call: {memory_calls:?}");
}

#[tokio::test]
async fn the_snapshot_renders_the_sessions() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    let text = render_text(&mut app, 140, 40);
    assert!(text.contains("Stub session alpha"), "{text}");
    assert!(text.contains("Stub session beta"), "{text}");
}

#[tokio::test]
async fn a_conversation_loads_by_the_batch_reader() {
    let stub = StubDaemon::start().await;
    let alpha = stub
        .sessions()
        .into_iter()
        .find(|session| session.title.as_deref() == Some("Stub session alpha"))
        .unwrap_or_else(|| panic!("fixture session"));
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    let result = tokio::time::timeout(STARTUP_LIMIT, app.conversation_poll_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("the hydration poll never answered"))
        .unwrap_or_else(|| panic!("the poll channel closed"));
    assert!(!result.batch_unsupported);
    app.apply_conversation_poll_result(result);

    assert!(stub.call_count("GetConversationsSince") >= 1);
    assert_eq!(stub.call_count("GetConversation"), 0);
    let events = app
        .sessions
        .get(&alpha.id)
        .map(|state| state.events.len())
        .unwrap_or_default();
    assert_eq!(events, 2, "the conversation arrived through the batch read");
}

#[tokio::test]
async fn a_conversation_loads_by_the_single_read_when_the_batch_is_refused() {
    let stub = StubDaemon::start().await;
    stub.refuse_method("GetConversationsSince");
    let alpha = stub
        .sessions()
        .into_iter()
        .find(|session| session.title.as_deref() == Some("Stub session alpha"))
        .unwrap_or_else(|| panic!("fixture session"));
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    let result = tokio::time::timeout(STARTUP_LIMIT, app.conversation_poll_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("the hydration poll never answered"))
        .unwrap_or_else(|| panic!("the poll channel closed"));
    assert!(
        result.batch_unsupported,
        "method-not-found marks the batch unsupported"
    );
    app.apply_conversation_poll_result(result);

    assert!(
        !app.poll.batch_fetch_supported,
        "the batch read is not asked again"
    );
    assert_eq!(stub.call_count("GetConversationsSince"), 1);
    assert!(stub.call_count("GetConversation") >= 1);
    let events = app
        .sessions
        .get(&alpha.id)
        .map(|state| state.events.len())
        .unwrap_or_default();
    assert_eq!(
        events, 2,
        "the conversation arrived through the single read"
    );
}

#[tokio::test]
async fn a_launch_is_sent_in_the_shape_the_client_sends_today() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    let known = stub.sessions().len();

    let accepted = app
        .launch_session(
            "stub launch query",
            Some(std::path::Path::new("/tmp")),
            None,
        )
        .await;
    assert!(accepted, "the launch was admitted");
    let result = tokio::time::timeout(STARTUP_LIMIT, app.interactive_launch_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("the launch never answered"))
        .unwrap_or_else(|| panic!("the launch channel closed"));
    let session_id = result
        .accepted
        .unwrap_or_else(|error| panic!("the launch was refused: {error}"));

    let calls = stub.calls_to("LaunchSession");
    assert_eq!(calls.len(), 1);
    let params = &calls[0].params;
    let expected_keys: BTreeSet<String> = [
        "query",
        "title",
        "working_dir",
        "provider",
        "model",
        "system_prompt",
        "session_kind",
        "project_id",
        "max_retries",
        "effort",
        "parent_id",
        "sandbox",
        "tags",
        "workflow_id",
        "workflow_id_override",
    ]
    .iter()
    .map(|key| (*key).to_string())
    .collect();
    assert_eq!(string_keys(params), expected_keys, "{params}");
    assert_eq!(params["query"], "stub launch query");
    assert_eq!(params["working_dir"], "/tmp");
    assert!(params["provider"].is_string(), "{params}");
    assert_eq!(params["tags"], serde_json::json!(["untagged"]));
    let sessions = stub.sessions();
    assert_eq!(sessions.len(), known + 1);
    assert!(sessions.iter().any(|session| session.id == session_id));
}

#[tokio::test]
async fn a_continue_is_sent_in_the_shape_the_client_sends_today() {
    let stub = StubDaemon::start().await;
    let beta = stub
        .sessions()
        .into_iter()
        .find(|session| session.title.as_deref() == Some("Stub session beta"))
        .unwrap_or_else(|| panic!("fixture session"));
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    assert!(app.continue_session(beta.id, "go on").await);

    let calls = stub.calls_to("ContinueSession");
    assert_eq!(calls.len(), 1);
    let params = &calls[0].params;
    let expected_keys: BTreeSet<String> = ["session_id", "query", "idempotency_key"]
        .iter()
        .map(|key| (*key).to_string())
        .collect();
    assert_eq!(string_keys(params), expected_keys, "{params}");
    assert_eq!(params["session_id"], beta.id.to_string());
    assert_eq!(params["query"], "go on");
    let key = params["idempotency_key"].as_str().unwrap_or_default();
    assert!(uuid::Uuid::parse_str(key).is_ok(), "{params}");
    assert_eq!(
        stub.call_count("QueueOperatorMessage"),
        0,
        "an idle session is continued, not queued"
    );
}

#[tokio::test]
async fn fixtures_can_be_replaced_before_start() {
    let mut fixtures = StubFixtures::seed();
    fixtures.sessions.truncate(1);
    let stub = StubDaemon::start_with(fixtures).await;
    let mut client = stub.client();
    client
        .connect()
        .await
        .unwrap_or_else(|error| panic!("connect: {error}"));
    let sessions = client
        .list_sessions()
        .await
        .unwrap_or_else(|error| panic!("ListSessions: {error}"));
    assert_eq!(sessions.len(), 1);
    assert_eq!(stub.connection_count(), 1);
}

fn issue_reads(stub: &StubDaemon) -> usize {
    ["ListIssuesPage", "GetIssueBoard"]
        .iter()
        .map(|method| stub.call_count(method))
        .sum()
}

async fn wait_for_todo_read(app: &mut App) {
    let deadline = tokio::time::Instant::now() + STARTUP_LIMIT;
    while app
        .todo_refresh_handle
        .as_ref()
        .is_some_and(|handle| !handle.is_finished())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the to-do read never finished"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const SETTLE: Duration = Duration::from_millis(250);

async fn settle(app: &mut App) {
    tokio::time::sleep(SETTLE).await;
    while let Ok(result) = app.hierarchy_fetch_rx.try_recv() {
        app.apply_hierarchy_fetch_result(result);
    }
    while let Ok(result) = app.model_segments_fetch_rx.try_recv() {
        app.apply_model_segments_fetch_result(result);
    }
    while let Ok(event) = app.issues_rx.try_recv() {
        app.apply_issue_workspace_event(event);
    }
}

async fn reconnect(app: &mut App) {
    start_up(app).await;
    settle(app).await;
}

#[tokio::test]
async fn the_to_do_loop_stops_asking_after_method_not_found_until_a_reconnect() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    assert_eq!(stub.call_count("OperatorTodoList"), 0);

    for _ in 0..5 {
        app.todo_next_refresh_at = std::time::Instant::now();
        app.poll_todo_panel().await;
        wait_for_todo_read(&mut app).await;
    }
    assert_eq!(
        stub.call_count("OperatorTodoList"),
        1,
        "one refused read, then none"
    );

    reconnect(&mut app).await;
    for _ in 0..3 {
        app.todo_next_refresh_at = std::time::Instant::now();
        app.poll_todo_panel().await;
        wait_for_todo_read(&mut app).await;
    }
    assert_eq!(stub.call_count("OperatorTodoList"), 2, "one new attempt");
}

#[tokio::test]
async fn the_issues_tick_stops_asking_after_method_not_found_until_a_reconnect() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    app.tabs[0].project_id = Some(uuid::Uuid::new_v4());
    let pane_id = app.open_or_focus_issues();
    settle(&mut app).await;
    assert_eq!(issue_reads(&stub), 1);

    let far = super::issues::now_ms() + 10_000_000;
    for round in 1..=5 {
        app.issue_workspace_tick(far * round);
        settle(&mut app).await;
    }
    assert_eq!(issue_reads(&stub), 1, "the tick does not ask again");

    reconnect(&mut app).await;
    app.issue_workspace_tick(far * 10);
    settle(&mut app).await;
    app.issue_workspace_tick(far * 11);
    settle(&mut app).await;
    assert_eq!(issue_reads(&stub), 2, "one new attempt");
    let _ = pane_id;
}

#[tokio::test]
async fn navigation_fetches_stop_asking_after_method_not_found_until_a_reconnect() {
    let stub = StubDaemon::start().await;
    let alpha = stub
        .sessions()
        .into_iter()
        .find(|session| session.title.as_deref() == Some("Stub session alpha"))
        .unwrap_or_else(|| panic!("fixture session"));
    let archived = stub
        .sessions()
        .into_iter()
        .find(|session| session.title.as_deref() == Some("Stub session beta"))
        .unwrap_or_else(|| panic!("fixture session"));
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    settle(&mut app).await;
    // After the start-up root read: against a daemon without child lists that
    // read is the full list, which would put the stub's own status back.
    if let Some(state) = app.sessions.get_mut(&archived.id) {
        state.session.status = rsi_common::types::SessionStatus::Archived;
    }
    assert_eq!(
        stub.call_count("ListSessionChildren"),
        1,
        "the start-up root read"
    );

    for _ in 0..4 {
        app.trigger_hierarchy_fetch_immediate(None);
        app.invalidate_hierarchy_node(None);
        app.trigger_model_segments_fetch_if_needed(alpha.id);
        settle(&mut app).await;
    }
    assert_eq!(stub.call_count("ListSessionChildren"), 1);
    assert_eq!(stub.call_count("GetModelSegments"), 1);

    reconnect(&mut app).await;
    if let Some(state) = app.sessions.get_mut(&archived.id) {
        state.session.status = rsi_common::types::SessionStatus::Archived;
    }
    for _ in 0..3 {
        app.trigger_hierarchy_fetch_immediate(None);
        app.trigger_model_segments_fetch_if_needed(alpha.id);
        settle(&mut app).await;
    }
    assert_eq!(stub.call_count("ListSessionChildren"), 2);
    assert_eq!(stub.call_count("GetModelSegments"), 2);
}

#[tokio::test]
async fn model_discovery_stops_asking_after_method_not_found_until_a_reconnect() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    let provider = rsi_common::types::SessionProvider::Local;

    for _ in 0..5 {
        let mut client = stub.client();
        client
            .connect()
            .await
            .unwrap_or_else(|error| panic!("connect: {error}"));
        let refused = client.discover_models(provider).await;
        assert!(refused.is_err_and(|error| error.is_method_not_found()));
    }
    assert_eq!(stub.call_count("DiscoverModels"), 1);

    reconnect(&mut app).await;
    for _ in 0..3 {
        let mut client = stub.client();
        client
            .connect()
            .await
            .unwrap_or_else(|error| panic!("connect: {error}"));
        let _ = client.discover_models_with_capabilities(provider).await;
    }
    assert_eq!(stub.call_count("DiscoverModels"), 2);
}

#[tokio::test]
async fn a_refusal_on_one_socket_is_not_remembered_on_another() {
    let first = StubDaemon::start().await;
    let second = StubDaemon::start().await;
    let mut client = first.client();
    client
        .connect()
        .await
        .unwrap_or_else(|error| panic!("connect: {error}"));
    let _ = client.get_fleet_overview().await;
    assert!(client.method_refused("GetFleetOverview"));
    assert!(!second.client().method_refused("GetFleetOverview"));
}

fn last_toast(app: &App) -> String {
    app.notifications
        .back()
        .map(|notification| notification.message.clone())
        .unwrap_or_default()
}

fn assert_one_plain_line(text: &str, feature: &str) {
    let sentence = format!("This daemon does not support {feature}.");
    assert!(text.contains(&sentence), "{text}");
    assert!(!text.contains("RPC error"), "{text}");
    assert!(!text.contains("-32601"), "{text}");
    assert!(!text.contains("Method not found"), "{text}");
    assert!(!text.contains('\n'), "{text}");
}

fn assert_screen_usable(app: &mut App) {
    assert!(
        matches!(app.input_mode, crate::types::InputMode::Normal),
        "input mode is back to normal"
    );
    let text = render_text(app, 140, 40);
    assert!(!text.is_empty());
}

fn focus_detail(app: &mut App, session_id: uuid::Uuid) {
    app.tabs[0].layout = SplitNode::Leaf {
        pane: Pane::SessionDetail { session_id },
        id: PaneId(0),
    };
    app.tabs[0].focused_pane = PaneId(0);
}

fn fixture_id(stub: &StubDaemon, title: &str) -> uuid::Uuid {
    stub.sessions()
        .into_iter()
        .find(|session| session.title.as_deref() == Some(title))
        .unwrap_or_else(|| panic!("fixture session {title}"))
        .id
}

#[tokio::test]
async fn method_not_found_reads_as_one_plain_line_and_other_errors_are_unchanged() {
    let stub = StubDaemon::start().await;
    let mut client = stub.client();
    client
        .connect()
        .await
        .unwrap_or_else(|error| panic!("connect: {error}"));

    let refused = client.get_fleet_overview().await.map(drop);
    let text = refused.err().map(|error| error.to_string());
    assert_eq!(
        text.as_deref(),
        Some("This daemon does not support get fleet overview.")
    );
    let invalid = client.get_session(uuid::Uuid::new_v4()).await.map(drop);
    let text = invalid.err().map(|error| error.to_string());
    assert!(
        text.as_deref()
            .is_some_and(|line| line.starts_with("RPC error (-32602)")),
        "{text:?}"
    );
}

#[tokio::test]
async fn start_up_shows_no_toast_for_the_custom_provider_list_the_daemon_lacks() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    assert!(stub.call_count("ListCustomProviders") >= 1);
    let toasts: Vec<String> = app
        .notifications
        .iter()
        .map(|notification| notification.message.clone())
        .collect();
    assert!(
        toasts
            .iter()
            .all(|toast| !toast.contains("custom providers") && !toast.contains("does not support")),
        "{toasts:?}"
    );
}

#[tokio::test]
async fn a_command_line_command_the_daemon_lacks_shows_the_one_line() {
    let stub = StubDaemon::start().await;
    let beta = fixture_id(&stub, "Stub session beta");
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    focus_detail(&mut app, beta);

    for _ in 0..2 {
        let crate::commands::CommandResult::LcAction(action) =
            crate::commands::parse_command("rotation-abandon")
        else {
            panic!("rotation-abandon parses to an action");
        };
        app.notifications.clear();
        crate::action_handler::dispatch_lc_action(&mut app, action).await;
    }

    assert_eq!(stub.call_count("AbandonBlockedRotation"), 1);
    let toast = last_toast(&app);
    assert!(toast.starts_with("Abandon failed: "), "{toast}");
    assert_one_plain_line(&toast, "abandon blocked rotation");
    assert_screen_usable(&mut app);
}

#[tokio::test]
async fn a_key_action_the_daemon_lacks_shows_the_one_line() {
    let stub = StubDaemon::start().await;
    let beta = fixture_id(&stub, "Stub session beta");
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    focus_detail(&mut app, beta);

    app.notifications.clear();
    crate::action_handler::dispatch_lc_action(
        &mut app,
        crate::modalkit_types::LcAction::ToggleRotationDisabled,
    )
    .await;

    assert_eq!(stub.call_count("ToggleRotationDisabled"), 1);
    let toast = last_toast(&app);
    assert!(toast.starts_with("Toggle rotation failed: "), "{toast}");
    assert_one_plain_line(&toast, "toggle rotation disabled");
    assert_screen_usable(&mut app);
}

/// `<Space>k` is a retired chord, reserved as a no-op: the leader and the key
/// are taken together and nothing happens. The selection stays on its row,
/// the daemon is sent nothing and no notice is raised. `k` alone still moves
/// the selection up one row, also as the next key after `<Space>k`.
#[tokio::test]
async fn space_k_moves_nothing_sends_no_request_and_raises_no_notice() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    async fn press(app: &mut App, keys: &str) {
        for key in keys.chars() {
            crate::event::step_once(app, KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))
                .await;
        }
        drain_actions(app).await;
    }
    // Every request the stub has received, once two readings a moment apart
    // agree: a request still on its way is counted before the keys are.
    async fn settled_calls(stub: &StubDaemon) -> std::collections::BTreeMap<String, usize> {
        let mut seen = stub.methods_called();
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let now = stub.methods_called();
            if now == seen {
                return now;
            }
            seen = now;
        }
        panic!("the stub daemon kept receiving requests: {seen:?}");
    }
    fn notices(app: &App) -> Vec<String> {
        app.notifications
            .iter()
            .map(|notice| notice.message.clone())
            .collect()
    }

    let stub = StubDaemon::start().await;
    let alpha = fixture_id(&stub, "Stub session alpha");
    let beta = fixture_id(&stub, "Stub session beta");
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    render_text(&mut app, 140, 40);
    press(&mut app, "jj").await;
    let row = app.selected_session_id();
    let calls = settled_calls(&stub).await;
    app.notifications.clear();

    press(&mut app, " k").await;

    assert_eq!(
        app.selected_session_id(),
        row,
        "`<Space>k` left the selection on its row"
    );
    assert_eq!(notices(&app), Vec::<String>::new());
    assert_eq!(
        settled_calls(&stub).await,
        calls,
        "`<Space>k` sent no request"
    );
    assert!(!app.vim_machine_pending, "no key is waited for");
    assert_screen_usable(&mut app);

    press(&mut app, "k").await;

    let above = app.selected_session_id();
    assert_ne!(above, row, "`k` alone moved the selection up one row");
    let rows = [Some(alpha), Some(beta)];
    assert!(
        rows.contains(&row) && rows.contains(&above),
        "{row:?} {above:?}"
    );
    assert_eq!(notices(&app), Vec::<String>::new());
}

#[tokio::test]
async fn archiving_a_session_the_daemon_cannot_archive_keeps_it_and_shows_the_one_line() {
    let stub = StubDaemon::start().await;
    let beta = fixture_id(&stub, "Stub session beta");
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    app.notifications.clear();
    app.archive_session_by_id(beta).await;

    assert_eq!(stub.call_count("ArchiveSession"), 1);
    let toast = last_toast(&app);
    assert!(toast.starts_with("Archive failed: "), "{toast}");
    assert_one_plain_line(&toast, "archive session");
    assert!(app.sessions.contains_key(&beta), "the session stays listed");
    assert_screen_usable(&mut app);
}

#[tokio::test]
async fn continuing_a_running_session_degrades_with_the_one_line() {
    let stub = StubDaemon::start().await;
    let alpha = fixture_id(&stub, "Stub session alpha");
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    app.notifications.clear();
    let accepted = app.continue_session(alpha, "go on").await;

    assert!(!accepted, "the message was not queued");
    assert_eq!(stub.call_count("QueueOperatorMessage"), 1);
    assert_eq!(stub.call_count("ContinueSession"), 0);
    let toast = last_toast(&app);
    assert!(toast.starts_with("Queue failed: "), "{toast}");
    assert_one_plain_line(&toast, "queue operator message");
    assert_screen_usable(&mut app);
}

// #9523: the seed's first daemon serves neither a push stream nor
// `ListSessionChildren`. Before this the session list was read once at
// start-up and never again: a session the terminal itself launched got no
// row, and a row never left Running.

fn set_status(stub: &StubDaemon, id: uuid::Uuid, status: rsi_common::types::SessionStatus) {
    let mut sessions = stub.sessions();
    for session in &mut sessions {
        if session.id == id {
            session.status = status;
            session.updated_at = chrono::Utc::now();
        }
    }
    stub.set_sessions(sessions);
}

#[tokio::test]
async fn without_push_the_session_list_is_read_again_from_list_sessions() {
    use rsi_common::types::SessionStatus;
    let stub = StubDaemon::start().await;
    let alpha = fixture_id(&stub, "Stub session alpha");
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    settle(&mut app).await;
    assert!(
        app.session_list_is_poll_fed(),
        "the stub advertises no push"
    );
    let reads_at_start = stub.call_count("ListSessions");

    // A row another client created (or a refused launch left) appears.
    let foreign = crate::stub_daemon::fixture_session("Made elsewhere", SessionStatus::Failed);
    let mut sessions = stub.sessions();
    sessions.push(foreign.clone());
    stub.set_sessions(sessions);
    app.refresh_poll_fed_session_list();
    settle(&mut app).await;
    assert_eq!(
        app.sessions
            .get(&foreign.id)
            .map(|state| state.session.status),
        Some(SessionStatus::Failed),
        "the new row is in the terminal's list"
    );
    assert!(render_text(&mut app, 140, 30).contains("Made elsewhere"));

    // A status the daemon changed reaches the row.
    assert_eq!(app.sessions[&alpha].session.status, SessionStatus::Running);
    set_status(&stub, alpha, SessionStatus::Completed);
    app.refresh_poll_fed_session_list();
    settle(&mut app).await;
    assert_eq!(
        app.sessions[&alpha].session.status,
        SessionStatus::Completed
    );

    assert_eq!(stub.call_count("ListSessions"), reads_at_start + 2);
    assert_eq!(
        stub.call_count("ListSessionChildren"),
        1,
        "the refused method is not asked again"
    );
}

#[tokio::test]
async fn without_push_a_launch_from_the_terminal_gets_its_row() {
    let stub = StubDaemon::start().await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    settle(&mut app).await;

    let admitted = app
        .launch_session("poll fed launch", Some(std::path::Path::new("/tmp")), None)
        .await;
    assert!(admitted, "the launch was admitted");
    let result = tokio::time::timeout(STARTUP_LIMIT, app.interactive_launch_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("the launch never answered"))
        .unwrap_or_else(|| panic!("the launch channel closed"));
    let session_id = result
        .accepted
        .clone()
        .unwrap_or_else(|error| panic!("the launch was refused: {error}"));
    assert!(
        !app.sessions.contains_key(&session_id),
        "the answer alone carries no row"
    );
    assert!(app.apply_interactive_launch_result(result));
    settle(&mut app).await;
    assert!(
        app.sessions.contains_key(&session_id),
        "the launched session has a row without any push event"
    );
}

#[tokio::test]
async fn without_push_a_settled_session_gets_one_more_transcript_read() {
    use rsi_common::types::SessionStatus;
    let stub = StubDaemon::start().await;
    let alpha = fixture_id(&stub, "Stub session alpha");
    let beta = fixture_id(&stub, "Stub session beta");
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    settle(&mut app).await;
    while let Ok(result) = app.focus_fetch_rx.try_recv() {
        app.apply_focus_fetch_result(result);
    }
    // Both transcripts were read up to some point.
    for id in [alpha, beta] {
        if let Some(state) = app.sessions.get_mut(&id) {
            state.last_sequence = Some(1);
        }
    }
    app.focus_fetch_inflight.clear();

    // alpha settles; beta is untouched.
    set_status(&stub, alpha, SessionStatus::Completed);
    app.refresh_poll_fed_session_list();
    settle(&mut app).await;
    assert!(
        app.focus_fetch_inflight.contains(&alpha),
        "the settled session's last events are read"
    );
    assert!(
        !app.focus_fetch_inflight.contains(&beta),
        "an unchanged session is not read again"
    );
}

// A rename the daemon refuses must not read as done: the overlay and the
// `SubmitSessionTitle` action show the daemon's line and keep the old title.

async fn rename_through_the_overlay(app: &mut App, session_id: uuid::Uuid, title: &str) {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    app.overlay = crate::types::OverlayState::RenameSession {
        session_id,
        title: title.to_string(),
    };
    app.notifications.clear();
    crate::overlay::handle_overlay_key(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await;
}

#[tokio::test]
async fn a_rename_the_daemon_refuses_keeps_the_old_title_and_shows_the_one_line() {
    let stub = StubDaemon::start().await;
    let beta = fixture_id(&stub, "Stub session beta");
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    rename_through_the_overlay(&mut app, beta, "Renamed on the terminal").await;

    assert_eq!(stub.call_count("UpdateSessionTitle"), 1);
    let toast = last_toast(&app);
    assert!(toast.starts_with("Rename failed: "), "{toast}");
    assert_one_plain_line(&toast, "update session title");
    assert!(
        app.notifications
            .iter()
            .all(|notification| notification.message != "Title updated"),
        "no success notice"
    );
    assert_eq!(
        app.sessions
            .get(&beta)
            .and_then(|state| state.session.title.as_deref()),
        Some("Stub session beta"),
        "the old title stays"
    );
    assert_screen_usable(&mut app);
}

#[tokio::test]
async fn the_submit_session_title_action_keeps_the_old_title_when_refused() {
    let stub = StubDaemon::start().await;
    let beta = fixture_id(&stub, "Stub session beta");
    let mut app = app_for(&stub);
    start_up(&mut app).await;

    app.notifications.clear();
    crate::action_handler::dispatch_lc_action(
        &mut app,
        crate::modalkit_types::LcAction::SubmitSessionTitle(beta, "Another".to_string()),
    )
    .await;

    assert_eq!(stub.call_count("UpdateSessionTitle"), 1);
    assert_one_plain_line(&last_toast(&app), "update session title");
    assert_eq!(
        app.sessions
            .get(&beta)
            .and_then(|state| state.session.title.as_deref()),
        Some("Stub session beta")
    );
}

#[tokio::test]
async fn a_rename_the_daemon_accepts_changes_the_title_and_says_so() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    let socket_path = crate::test_support::short_socket_path("rename-accepted");
    let listener = UnixListener::bind(&socket_path).expect("bind test daemon socket");
    app.client = crate::client::DaemonClient::new(socket_path.clone());
    app.client.connect().await.expect("connect test daemon");
    let rpc = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept rename");
        let (reader, mut writer) = stream.into_split();
        let mut line = String::new();
        BufReader::new(reader)
            .read_line(&mut line)
            .await
            .expect("read rename");
        let request: serde_json::Value = serde_json::from_str(&line).expect("decode rename");
        let answer = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": { "ok": true },
        });
        writer
            .write_all(format!("{answer}\n").as_bytes())
            .await
            .expect("answer rename");
        request
    });

    rename_through_the_overlay(&mut app, session_id, "Accepted title").await;
    let request = rpc.await.expect("rename daemon task");
    std::fs::remove_file(&socket_path).expect("remove test daemon socket");

    assert_eq!(request["method"], "UpdateSessionTitle");
    assert_eq!(request["params"]["session_id"], session_id.to_string());
    assert_eq!(request["params"]["title"], "Accepted title");
    assert_eq!(last_toast(&app), "Title updated");
    assert_eq!(
        app.sessions
            .get(&session_id)
            .and_then(|state| state.session.title.as_deref()),
        Some("Accepted title")
    );
}

// A daemon that advertises a push stream but refuses `Subscribe` must not
// leave the terminal deaf: the list is polled, and the terminal says so once.
// The seed's own daemon advertises no stream, so its path is the one above
// (`a_capability_the_daemon_does_not_advertise_is_not_used`) and is unchanged.

#[tokio::test]
async fn a_refused_subscribe_falls_back_to_the_poll_fed_list_and_says_so_once() {
    use rsi_common::types::SessionStatus;
    let mut fixtures = StubFixtures::seed();
    fixtures.capabilities.push_notifications = true;
    let stub = StubDaemon::start_with(fixtures).await;
    let mut app = app_for(&stub);
    start_up(&mut app).await;
    assert!(app.poll.push_supported, "the daemon advertised a stream");
    assert!(app.notification_stream.is_some(), "the stream was opened");

    let mut stream = app
        .notification_stream
        .take()
        .unwrap_or_else(|| panic!("the stream"));
    let event = tokio::time::timeout(STARTUP_LIMIT, stream.recv())
        .await
        .unwrap_or_else(|_| panic!("the refusal did not arrive"))
        .unwrap_or_else(|| panic!("the stream ended without a report"));
    app.notification_stream = Some(stream);
    app.notifications.clear();
    assert!(app.apply_notification_stream_event(event));

    assert_eq!(stub.call_count("Subscribe"), 1);
    assert!(app.notification_stream.is_none(), "no dead stream is kept");
    assert!(!app.poll.push_supported, "the poll-fed mode is on");
    assert!(app.poll.connected, "a refusal is not a lost connection");
    assert!(app.session_list_is_poll_fed());
    let notices: Vec<String> = app
        .notifications
        .iter()
        .map(|notification| notification.message.clone())
        .collect();
    assert_eq!(notices.len(), 1, "said once: {notices:?}");
    assert!(
        notices[0].contains("Live updates are off")
            && notices[0].contains("This daemon does not support subscribe")
            && notices[0].contains("polled"),
        "{notices:?}"
    );

    // The read the refusal started is let finish, then a row made elsewhere
    // appears by the next read, without a push event.
    settle(&mut app).await;
    let launched = crate::stub_daemon::fixture_session("Made elsewhere", SessionStatus::Failed);
    let mut sessions = stub.sessions();
    sessions.push(launched.clone());
    stub.set_sessions(sessions);
    app.refresh_poll_fed_session_list();
    settle(&mut app).await;
    assert!(app.sessions.contains_key(&launched.id), "the row appears");
}

#[tokio::test]
async fn harness_key_form_9680() {
    use crate::event::step_once;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    let stub = StubDaemon::start().await;
    let mut app = Box::new(app_for(&stub));
    app.client.connect().await.unwrap();
    app.poll.connected = true;
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let mut screen = |app: &mut App| {
        terminal.draw(|f| crate::ui::render(f, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>()
    };
    step_once(&mut app, key(KeyCode::F(8))).await;
    assert_eq!(stub.call_count("GetHarnessKeys"), 1);
    assert!(screen(&mut app).contains("sample"));
    for finish in [KeyCode::Esc, KeyCode::Enter, KeyCode::Enter] {
        step_once(&mut app, key(KeyCode::Enter)).await;
        step_once(&mut app, key(KeyCode::Char('a'))).await;
        assert!(crate::overlay::try_paste_text_overlay(
            &mut app,
            "secret-9680"
        ));
        assert!(!screen(&mut app).contains("secret-9680"));
        step_once(&mut app, key(finish)).await;
        assert!(!screen(&mut app).contains("secret-9680"));
        if finish == KeyCode::Esc {
            assert_eq!(stub.call_count("SetHarnessKey"), 0);
        }
    }
    let writes = stub.calls_to("SetHarnessKey");
    assert_eq!(writes.len(), 2);
    // A paste replaces what was typed.
    assert!(
        writes
            .iter()
            .all(|c| c.params == serde_json::json!({"route":"sample","key":"secret-9680"}))
    );
    step_once(&mut app, key(KeyCode::Delete)).await;
    assert_eq!(stub.call_count("ClearHarnessKey"), 0);
    step_once(&mut app, key(KeyCode::Enter)).await;
    assert_eq!(
        stub.calls_to("ClearHarnessKey")[0].params,
        serde_json::json!({"route":"sample"})
    );
}

#[tokio::test]
async fn harness_key_paste_arrives_once_9680() {
    use crate::event::step_once;
    use crate::harness_keys::TEST_CLIPBOARD;
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    let stub = StubDaemon::start().await;
    let mut app = Box::new(app_for(&stub));
    app.client.connect().await.unwrap();
    app.poll.connected = true;
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let ctrl_v = |kind| KeyEvent::new_with_kind(KeyCode::Char('v'), KeyModifiers::CONTROL, kind);
    let bracketed = |app: &mut App, text| {
        assert!(crate::overlay::try_paste_text_overlay(app, text));
    };
    TEST_CLIPBOARD.set(Some("clip-9680\n"));
    step_once(&mut app, key(KeyCode::F(8))).await;

    // A bracketed paste with a trailing newline, sent twice by one press.
    step_once(&mut app, key(KeyCode::Enter)).await;
    bracketed(&mut app, "line-9680\r\n");
    bracketed(&mut app, "line-9680\r\n");
    step_once(&mut app, key(KeyCode::Enter)).await;
    // Ctrl+V that the terminal reports only as a release.
    step_once(&mut app, key(KeyCode::Enter)).await;
    step_once(&mut app, ctrl_v(KeyEventKind::Release)).await;
    step_once(&mut app, key(KeyCode::Enter)).await;
    // Ctrl+V and the bracketed paste of the same clipboard.
    step_once(&mut app, key(KeyCode::Enter)).await;
    step_once(&mut app, ctrl_v(KeyEventKind::Press)).await;
    bracketed(&mut app, "clip-9680\n");
    step_once(&mut app, ctrl_v(KeyEventKind::Release)).await;
    step_once(&mut app, key(KeyCode::Enter)).await;
    TEST_CLIPBOARD.set(None);

    let sent: Vec<_> = stub
        .calls_to("SetHarnessKey")
        .into_iter()
        .map(|call| call.params["key"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent, ["line-9680", "clip-9680", "clip-9680"]);
}

#[tokio::test]
async fn harness_key_paste_replaces_whenever_it_arrives_9680() {
    use crate::event::step_once;
    use crate::harness_keys::TEST_CLIPBOARD;
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    let stub = StubDaemon::start().await;
    let mut app = Box::new(app_for(&stub));
    app.client.connect().await.unwrap();
    app.poll.connected = true;
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let release = KeyEvent::new_with_kind(
        KeyCode::Char('v'),
        KeyModifiers::CONTROL,
        KeyEventKind::Release,
    );
    let bracketed = |app: &mut App| {
        assert!(crate::overlay::try_paste_text_overlay(app, "clip-9680"));
    };
    let later = || tokio::time::sleep(std::time::Duration::from_millis(200));
    TEST_CLIPBOARD.set(Some("clip-9680"));
    step_once(&mut app, key(KeyCode::F(8))).await;

    // The paste event on key-down, the chord's release long after.
    step_once(&mut app, key(KeyCode::Enter)).await;
    bracketed(&mut app);
    later().await;
    step_once(&mut app, release).await;
    step_once(&mut app, key(KeyCode::Enter)).await;
    // The same two in the other order.
    step_once(&mut app, key(KeyCode::Enter)).await;
    step_once(&mut app, release).await;
    later().await;
    bracketed(&mut app);
    step_once(&mut app, key(KeyCode::Enter)).await;
    // A chord of another modifier types nothing.
    step_once(&mut app, key(KeyCode::Enter)).await;
    bracketed(&mut app);
    for modifier in [KeyModifiers::SUPER, KeyModifiers::META, KeyModifiers::HYPER] {
        step_once(&mut app, KeyEvent::new(KeyCode::Char('v'), modifier)).await;
    }
    step_once(&mut app, key(KeyCode::Enter)).await;
    TEST_CLIPBOARD.set(None);

    let sent: Vec<_> = stub
        .calls_to("SetHarnessKey")
        .into_iter()
        .map(|call| call.params["key"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent, ["clip-9680", "clip-9680", "clip-9680"]);
}
