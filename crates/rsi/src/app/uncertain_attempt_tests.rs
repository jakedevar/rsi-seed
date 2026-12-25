//! A continue the daemon answered `turn_attempt_uncertain`: the session is
//! read again, the row follows the daemon, its transcript is read once more,
//! and nothing is sent a second time.

use crate::app::session_actions::ContinueOutcome;
use crate::app::{App, FocusFetchResult};
use crate::client::DaemonClient;
use rsi_common::types::{ConversationEvent, Role, SessionStatus};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

const BEFORE: &str = "before-the-attempt";
const AFTER: &str = "after-the-attempt";
const UNCERTAIN_LINE: &str = "Attempt recorded; delivery unknown (invocation 0123abcd). Check the transcript before sending again.";
/// The transcript the terminal holds before the attempt: one event.
const SAID_BEFORE: &str = "question-typed-before-the-attempt";
/// What the daemon holds beyond it once the attempt was recorded.
const SAID_AFTER: &str = "answer-written-by-the-attempt";

/// What the stub answers to the first `ContinueSession`. Later ones are
/// answered null, except under `EachUncertain`.
#[derive(Clone, Copy)]
enum FirstContinue {
    Uncertain,
    Accepted,
    Refused,
    /// Every `ContinueSession` is answered `turn_attempt_uncertain`.
    EachUncertain,
}

/// What the stub answers to `GetConversation`.
#[derive(Clone, Copy)]
enum Transcript {
    /// The daemon's two events, those after the cursor the request names.
    Served,
    /// An error.
    Refused,
    /// Nothing: the request is read and never answered.
    NeverAnswered,
    /// The first read is held open until the test lets it go
    /// ([`Stub::let_the_held_read_go`]) and then answered with no event: it
    /// arrived before the attempt, when the daemon held nothing beyond the
    /// cursor. Later reads are `Served`.
    FirstHeldThenNothingNew,
    /// The first read is held open until the test lets it go and then
    /// refused. Later reads are `Served`.
    FirstHeldThenRefused,
    /// The first read is never answered, so it ends at the 3 s bound of a
    /// focus fetch. Later reads are `Served`.
    FirstNeverAnsweredThenServed,
}

/// How the stub ends one `GetConversation`.
enum ReadEnds {
    Served,
    NothingNew,
    Refused,
    NeverAnswered,
}

/// The session's transcript as the daemon holds it after the attempt.
fn daemon_events(session_id: Uuid) -> Vec<ConversationEvent> {
    vec![
        crate::stub_daemon::fixture_event(session_id, 1, Role::User, SAID_BEFORE),
        crate::stub_daemon::fixture_event(session_id, 2, Role::Assistant, SAID_AFTER),
    ]
}

/// The stub daemon: every request it saw, each with the number of the
/// connection it came on. Connection 0 is the App's own client; the later
/// ones are background reads.
struct Stub {
    seen: Arc<Mutex<Vec<(usize, Value)>>>,
    held_read: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

fn method_of(request: &Value) -> String {
    request["method"].as_str().unwrap_or_default().to_owned()
}

impl Stub {
    /// The methods seen on every connection.
    fn methods(&self) -> Vec<String> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .map(|(_, request)| method_of(request))
            .collect()
    }

    /// The requests of the App's own client, in order.
    fn own_requests(&self) -> Vec<Value> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .filter(|(connection, _)| *connection == 0)
            .map(|(_, request)| request.clone())
            .collect()
    }

    fn own_methods(&self) -> Vec<String> {
        self.own_requests().iter().map(method_of).collect()
    }

    /// Every `GetConversation` seen, each with the number of its connection.
    fn transcript_reads(&self) -> Vec<(usize, Value)> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .filter(|(_, request)| request["method"] == "GetConversation")
            .cloned()
            .collect()
    }

    /// Wait until the stub has seen `count` `GetConversation` requests.
    async fn has_seen_transcript_reads(&self, count: usize) {
        let seen = async {
            while self.transcript_reads().len() < count {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), seen)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "the stub sees {count} transcript reads: {:?}",
                    self.methods()
                )
            });
    }

    /// End the first `GetConversation`, which a `FirstHeld...` stub holds open.
    fn let_the_held_read_go(&self) {
        self.held_read.notify_one();
    }

    /// The key of every `ContinueSession` seen on any connection.
    fn continue_keys(&self) -> Vec<String> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .filter(|(_, request)| request["method"] == "ContinueSession")
            .map(|(_, request)| {
                request["params"]["idempotency_key"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }
}

/// In place of a row: the stub reads `GetSession` and never answers it.
const NEVER_ANSWERED: &str = "the stub never answers this read";

fn never_answered(_: &App, _: Uuid) -> Option<Value> {
    Some(json!(NEVER_ANSWERED))
}

/// In place of a row: the stub answers `GetSession` with an error.
fn refused_row(_: &App, _: Uuid) -> Option<Value> {
    None
}

/// [`app_on_stub_answering`] with a first continue answered
/// `turn_attempt_uncertain` and a transcript that is served.
async fn app_on_stub(row: impl Fn(&App, Uuid) -> Option<Value>) -> (App, Uuid, Stub) {
    app_on_stub_answering(row, FirstContinue::Uncertain, Transcript::Served).await
}

/// A one-session app on a stub socket that serves every connection. The
/// session is completed and the terminal holds the first event of its
/// transcript. The first continue is answered as `first_continue` says, later
/// ones null;
/// `GetSession` answers what `row` built (an error for `None`, and no answer
/// at all for [`never_answered`]); `GetConversation` answers as `transcript`
/// says;
/// `GetHealthStatus` names the session as held for recovery; anything else is
/// method-not-found.
async fn app_on_stub_answering(
    row: impl Fn(&App, Uuid) -> Option<Value>,
    first_continue: FirstContinue,
    transcript: Transcript,
) -> (App, Uuid, Stub) {
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    {
        let state = app.sessions.get_mut(&session_id).expect("session");
        state.session.title = Some(BEFORE.to_owned());
        state.session.status = SessionStatus::Completed;
    }
    // The fixture fills only the filtered order; an upsert rebuilds that one
    // from the full order.
    app.session_order = app.filtered_session_order.clone();
    let daemon_events = daemon_events(session_id);
    // The transcript as it was read before the attempt, through the path a
    // read's answer takes.
    app.apply_focus_fetch_result(FocusFetchResult {
        session_id,
        since_sequence: None,
        events: Ok(daemon_events[..1].to_vec()),
    });
    assert_eq!(app.sessions[&session_id].last_sequence, Some(1));
    let answered_row = row(&app, session_id);
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;

    let invocation = Uuid::from_u128(0x0123_abcd_4567_89ef_0123_4567_89ab_cdef);
    let health = json!({
        "persistence_queue_depth": 0, "persistence_queue_capacity": 1,
        "last_command_duration_ms": 0, "project_cache_size": 0,
        "startup_recovery_preserved_sessions": [
            {"session_id": session_id, "invocation_id": invocation, "reason": "attempt unproven"},
        ],
    });
    let seen = Arc::new(Mutex::new(Vec::<(usize, Value)>::new()));
    let recorded = seen.clone();
    let continues = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let transcript_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let held_read = Arc::new(tokio::sync::Notify::new());
    let let_go = held_read.clone();
    let task = tokio::spawn(async move {
        for connection in 0usize.. {
            let (stream, _) = listener.accept().await.expect("client");
            let (recorded, continues) = (recorded.clone(), continues.clone());
            let (answered_row, health) = (answered_row.clone(), health.clone());
            let (transcript_reads, let_go) = (transcript_reads.clone(), let_go.clone());
            let daemon_events = daemon_events.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).expect("request JSON");
                    recorded
                        .lock()
                        .expect("seen")
                        .push((connection, request.clone()));
                    let mut response = json!({"jsonrpc": "2.0", "id": request["id"]});
                    match (request["method"].as_str(), &answered_row) {
                        (Some("ContinueSession"), _) => {
                            let earlier =
                                continues.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            match (earlier, first_continue) {
                                (0, FirstContinue::Uncertain)
                                | (_, FirstContinue::EachUncertain) => {
                                    response["error"] =
                                        crate::app::app_test_helpers::turn_attempt_uncertain_error(
                                            invocation, false,
                                        );
                                }
                                (0, FirstContinue::Refused) => {
                                    response["error"] =
                                        json!({"code": -32000, "message": "continue refused"});
                                }
                                _ => response["result"] = Value::Null,
                            }
                        }
                        (Some("GetConversation"), _) => {
                            let earlier =
                                transcript_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let ends = match (transcript, earlier) {
                                (Transcript::FirstHeldThenNothingNew, 0) => {
                                    let_go.notified().await;
                                    ReadEnds::NothingNew
                                }
                                (Transcript::FirstHeldThenRefused, 0) => {
                                    let_go.notified().await;
                                    ReadEnds::Refused
                                }
                                (Transcript::FirstNeverAnsweredThenServed, 0) => {
                                    ReadEnds::NeverAnswered
                                }
                                (Transcript::Refused, _) => ReadEnds::Refused,
                                (Transcript::NeverAnswered, _) => ReadEnds::NeverAnswered,
                                _ => ReadEnds::Served,
                            };
                            match ends {
                                ReadEnds::NeverAnswered => continue,
                                ReadEnds::Refused => {
                                    response["error"] =
                                        json!({"code": -32000, "message": "transcript refused"});
                                }
                                ReadEnds::NothingNew => response["result"] = json!([]),
                                ReadEnds::Served => {
                                    let since = request["params"]["since_sequence"].as_i64();
                                    let events: Vec<&ConversationEvent> = daemon_events
                                        .iter()
                                        .filter(|event| {
                                            since.is_none_or(|since| {
                                                i64::from(event.sequence) > since
                                            })
                                        })
                                        .collect();
                                    response["result"] = json!(events);
                                }
                            }
                        }
                        (Some("GetSession"), Some(row)) if row == NEVER_ANSWERED => continue,
                        (Some("GetSession"), Some(row)) => response["result"] = row.clone(),
                        (Some("GetSession"), None) => {
                            response["error"] = json!({"code": -32000, "message": "read refused"});
                        }
                        (Some("GetHealthStatus"), _) => response["result"] = health.clone(),
                        _ => {
                            response["error"] =
                                json!({"code": -32601, "message": "Method not found"});
                        }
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
        session_id,
        Stub {
            seen,
            held_read,
            task,
            _directory: directory,
        },
    )
}

/// The session as the daemon holds it after the attempt: renamed and running.
fn changed_row(app: &App, session_id: Uuid) -> Option<Value> {
    let mut session = app.sessions[&session_id].session.clone();
    session.title = Some(AFTER.to_owned());
    session.status = SessionStatus::Running;
    Some(serde_json::to_value(&session).expect("session JSON"))
}

/// The text of the session list's body, one string per screen line.
fn list_rows(app: &mut App) -> Vec<String> {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    let pane = app.focused_pane().expect("list pane").clone();
    let mut terminal = Terminal::new(TestBackend::new(240, 40)).expect("terminal");
    terminal
        .draw(|frame| {
            crate::ui::session::render_session_list(
                frame,
                frame.area(),
                &pane,
                true,
                app,
                crate::ui::session::SessionListSurface::Full,
                None,
            );
        })
        .expect("render list");
    let buffer = terminal.backend().buffer().clone();
    let body = app.session_list_render.cards_area.expect("list body");
    (body.y..body.y + body.height)
        .map(|y| {
            (body.x..body.x + body.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect()
}

/// Let the due Health read start, finish and be applied, as the input loop does.
async fn run_the_due_health_read(app: &mut App) {
    app.poll_worker_pressure_refresh().await;
    let handle = app
        .worker_pressure_refresh_handle
        .as_ref()
        .expect("the Health read is due and started");
    let finished = async {
        while !handle.is_finished() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), finished)
        .await
        .expect("the Health read finishes");
    app.poll_worker_pressure_refresh().await;
}

#[tokio::test]
async fn an_uncertain_continue_reads_the_session_again_and_the_row_follows_the_daemon() {
    let (mut app, session_id, stub) = app_on_stub(changed_row).await;
    app.worker_pressure_next_refresh_at =
        std::time::Instant::now() + std::time::Duration::from_secs(600);
    let rows = list_rows(&mut app);
    assert!(
        rows.iter().any(|row| row.contains(BEFORE)),
        "{}",
        rows.join("\n")
    );

    let outcome = app.continue_session_outcome(session_id, "hello").await;

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    assert_eq!(stub.own_methods(), ["ContinueSession", "GetSession"]);
    assert_eq!(
        stub.own_requests()[1]["params"]["session_id"],
        json!(session_id)
    );
    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        [UNCERTAIN_LINE]
    );
    assert_eq!(
        app.sessions[&session_id].session.status,
        SessionStatus::Running
    );
    let rows = list_rows(&mut app);
    assert!(
        rows.iter().any(|row| row.contains(AFTER)),
        "the row shows what GetSession answered:\n{}",
        rows.join("\n")
    );
    assert!(
        app.worker_pressure_next_refresh_at <= std::time::Instant::now(),
        "the Health read is due at once"
    );

    // Health names the session as held: the row says how to recover it.
    run_the_due_health_read(&mut app).await;
    stub.task.abort();
    let rows = list_rows(&mut app);
    let row = rows
        .iter()
        .find(|row| row.contains(AFTER))
        .unwrap_or_else(|| panic!("the session is listed:\n{}", rows.join("\n")));
    assert!(row.contains("interrupt to recover"), "{row}");
}

#[tokio::test]
async fn a_failed_read_after_an_uncertain_continue_keeps_the_line_and_the_row() {
    let (mut app, session_id, stub) = app_on_stub(|_, _| None).await;

    let outcome = app.continue_session_outcome(session_id, "hello").await;
    stub.task.abort();

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    assert_eq!(stub.own_methods(), ["ContinueSession", "GetSession"]);
    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        [UNCERTAIN_LINE]
    );
    assert_eq!(
        app.sessions[&session_id].session.status,
        SessionStatus::Completed
    );
    let rows = list_rows(&mut app);
    assert!(
        rows.iter().any(|row| row.contains(BEFORE)),
        "{}",
        rows.join("\n")
    );
    assert!(
        app.poll.connected,
        "a refused read is not a lost connection"
    );
}

#[tokio::test]
async fn nothing_is_sent_again_after_an_uncertain_answer_and_a_retry_takes_a_new_key() {
    let (mut app, session_id, stub) = app_on_stub(changed_row).await;

    assert!(!app.continue_session(session_id, "hello").await);
    assert_eq!(
        app.unsent_continue_keys.len(),
        0,
        "the answer cleared the kept key"
    );
    assert!(app.poll.connected, "no reconnect follows the answer");
    // What the loop does by itself after the answer: a Health read, then time.
    run_the_due_health_read(&mut app).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        stub.continue_keys().len(),
        1,
        "the text went out once: {:?}",
        stub.methods()
    );
    assert!(
        stub.methods()
            .iter()
            .all(|method| method != "QueueOperatorMessage"),
        "{:?}",
        stub.methods()
    );

    // The operator sends the same text again. The row is set idle so that the
    // send is a continue; it is a new send, under a new key.
    app.sessions
        .get_mut(&session_id)
        .expect("session")
        .session
        .status = SessionStatus::Completed;
    assert!(app.continue_session(session_id, "hello").await);
    stub.task.abort();
    let keys = stub.continue_keys();
    assert_eq!(keys.len(), 2, "{:?}", stub.methods());
    assert!(!keys[0].is_empty());
    assert_ne!(
        keys[0], keys[1],
        "the uncertain attempt's key is not reused"
    );
}

#[tokio::test]
async fn a_read_the_daemon_never_answers_ends_at_its_bound_and_keeps_the_line_and_the_row() {
    let (mut app, session_id, stub) = app_on_stub(never_answered).await;
    let bound = std::time::Duration::from_millis(200);

    // The key path with a short bound; `continue_session_outcome` passes 10 s.
    let started = std::time::Instant::now();
    let outcome = app
        .continue_session_outcome_within(session_id, "hello", bound)
        .await;
    let waited = started.elapsed();

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    assert!(
        waited >= bound && waited < std::time::Duration::from_secs(5),
        "the key path came back after {waited:?}"
    );
    assert_eq!(stub.own_methods(), ["ContinueSession", "GetSession"]);
    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        [UNCERTAIN_LINE]
    );
    assert_eq!(
        app.sessions[&session_id].session.status,
        SessionStatus::Completed
    );
    let rows = list_rows(&mut app);
    assert!(
        rows.iter().any(|row| row.contains(BEFORE)),
        "{}",
        rows.join("\n")
    );
    assert!(
        app.poll.connected,
        "a read that ran out of time is not a lost connection"
    );

    // The connection is kept: the operator's next send goes out on it and its
    // answer is read.
    assert!(app.continue_session(session_id, "hello again").await);
    stub.task.abort();
    assert_eq!(
        stub.own_methods()[..3],
        ["ContinueSession", "GetSession", "ContinueSession"]
    );
}

/// The session's detail pane as it is drawn, one string per screen line.
fn transcript_rows(app: &mut App, session_id: Uuid) -> Vec<String> {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    let _pinned = crate::ui::theme::pin_theme_state();
    let (width, height) = (100u16, 40u16);
    if let Some(state) = app.sessions.get_mut(&session_id) {
        crate::ui::height::update_event_heights(state, width.saturating_sub(4));
    }
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            crate::ui::session::render_session_detail(
                frame,
                ratatui::layout::Rect::new(0, 0, width, height),
                session_id,
                true,
                app,
            );
        })
        .expect("render detail");
    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

fn shows(rows: &[String], text: &str) -> bool {
    rows.iter().any(|row| row.contains(text))
}

/// The answer of the transcript read that is in flight, applied as the event
/// loop applies it. Returns whether it changed the transcript.
async fn apply_the_transcript_read(app: &mut App) -> bool {
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), app.focus_fetch_rx.recv())
        .await
        .expect("the transcript read ends")
        .expect("a result");
    app.apply_focus_fetch_result(result)
}

/// The session as the daemon holds it after the attempt: renamed, and not
/// running.
fn settled_row(app: &App, session_id: Uuid) -> Option<Value> {
    let mut session = app.sessions[&session_id].session.clone();
    session.title = Some(AFTER.to_owned());
    session.status = SessionStatus::Completed;
    Some(serde_json::to_value(&session).expect("session JSON"))
}

#[tokio::test]
async fn after_an_uncertain_answer_the_transcript_of_a_session_that_is_not_running_is_read_once() {
    let (mut app, session_id, stub) = app_on_stub(settled_row).await;
    let rows = transcript_rows(&mut app, session_id);
    assert!(shows(&rows, SAID_BEFORE), "{}", rows.join("\n"));
    assert!(!shows(&rows, SAID_AFTER), "{}", rows.join("\n"));

    let outcome = app.continue_session_outcome(session_id, "hello").await;

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    assert_eq!(
        app.sessions[&session_id].session.status,
        SessionStatus::Completed,
        "the row came back not running, so no poll reads its transcript"
    );
    assert!(
        app.focus_fetch_inflight.contains(&session_id),
        "one read of the transcript is in flight when the key path comes back"
    );
    // The key path awaited the row and nothing else.
    assert_eq!(stub.own_methods(), ["ContinueSession", "GetSession"]);

    assert!(
        apply_the_transcript_read(&mut app).await,
        "the read brought the event the attempt wrote"
    );
    let rows = transcript_rows(&mut app, session_id);
    assert!(shows(&rows, SAID_BEFORE), "{}", rows.join("\n"));
    assert!(
        shows(&rows, SAID_AFTER),
        "the transcript shows what the attempt wrote:\n{}",
        rows.join("\n")
    );

    // One read, on a connection of its own, from the event already held.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    stub.task.abort();
    let reads = stub.transcript_reads();
    assert_eq!(reads.len(), 1, "{:?}", stub.methods());
    assert_ne!(reads[0].0, 0, "not on the App's own connection");
    assert_eq!(reads[0].1["params"]["session_id"], json!(session_id));
    assert_eq!(reads[0].1["params"]["since_sequence"], json!(1));
    assert!(app.focus_fetch_inflight.is_empty());
    assert_eq!(stub.continue_keys().len(), 1, "nothing was sent again");
    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        [UNCERTAIN_LINE]
    );
}

#[tokio::test]
async fn a_row_read_that_times_out_or_fails_still_starts_the_transcript_read() {
    let rows_read: [(&str, fn(&App, Uuid) -> Option<Value>); 2] =
        [("never answered", never_answered), ("refused", refused_row)];
    for (name, row) in rows_read {
        let (mut app, session_id, stub) = app_on_stub(row).await;

        let outcome = app
            .continue_session_outcome_within(
                session_id,
                "hello",
                std::time::Duration::from_millis(200),
            )
            .await;

        assert_eq!(outcome, ContinueOutcome::Uncertain, "{name}");
        assert_eq!(
            app.sessions[&session_id].session.title.as_deref(),
            Some(BEFORE),
            "{name}: the row read brought nothing"
        );
        assert!(app.focus_fetch_inflight.contains(&session_id), "{name}");
        assert!(apply_the_transcript_read(&mut app).await, "{name}");
        stub.task.abort();
        let rows = transcript_rows(&mut app, session_id);
        assert!(
            shows(&rows, SAID_AFTER),
            "{name}: the transcript shows what the attempt wrote:\n{}",
            rows.join("\n")
        );
        assert_eq!(stub.transcript_reads().len(), 1, "{name}");
        assert_eq!(
            crate::app::app_test_helpers::notification_texts(&app),
            [UNCERTAIN_LINE],
            "{name}"
        );
    }
}

#[tokio::test]
async fn the_key_path_does_not_wait_for_the_transcript_read() {
    let (mut app, session_id, stub) = app_on_stub_answering(
        settled_row,
        FirstContinue::Uncertain,
        Transcript::NeverAnswered,
    )
    .await;

    let started = std::time::Instant::now();
    let outcome = app.continue_session_outcome(session_id, "hello").await;
    let waited = started.elapsed();

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    assert!(
        waited < std::time::Duration::from_secs(2),
        "the key path came back after {waited:?}; the transcript read is bounded at 3 s"
    );
    assert!(app.focus_fetch_inflight.contains(&session_id));
    assert_eq!(stub.own_methods(), ["ContinueSession", "GetSession"]);
    assert_eq!(
        app.sessions[&session_id].session.title.as_deref(),
        Some(AFTER),
        "the row was read"
    );
    stub.task.abort();
}

#[tokio::test]
async fn a_transcript_read_in_flight_is_not_doubled_by_an_uncertain_answer() {
    let (mut app, session_id, stub) = app_on_stub_answering(
        settled_row,
        FirstContinue::Uncertain,
        Transcript::NeverAnswered,
    )
    .await;
    // The read the detail pane starts when the operator opens the session.
    app.trigger_focus_fetch_if_needed(session_id);
    assert!(app.focus_fetch_inflight.contains(&session_id));

    let outcome = app.continue_session_outcome(session_id, "hello").await;

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    stub.task.abort();
    assert_eq!(
        stub.transcript_reads().len(),
        1,
        "the read in flight is the only one: {:?}",
        stub.methods()
    );
    assert_eq!(app.focus_fetch_inflight.len(), 1);
}

#[tokio::test]
async fn an_accepted_and_a_failed_continue_start_no_transcript_read() {
    let answers = [
        (
            FirstContinue::Accepted,
            ContinueOutcome::Accepted,
            "Session resuming...",
        ),
        (
            FirstContinue::Refused,
            ContinueOutcome::Failed,
            "Continue failed: RPC error (-32000): continue refused",
        ),
    ];
    for (first_continue, expected, notice) in answers {
        let (mut app, session_id, stub) =
            app_on_stub_answering(settled_row, first_continue, Transcript::Served).await;

        let outcome = app.continue_session_outcome(session_id, "hello").await;

        assert_eq!(outcome, expected);
        assert_eq!(
            crate::app::app_test_helpers::notification_texts(&app),
            [notice]
        );
        assert!(
            app.focus_fetch_inflight.is_empty(),
            "{notice}: no transcript read is started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        stub.task.abort();
        assert_eq!(stub.own_methods(), ["ContinueSession"], "{notice}");
        assert!(
            stub.transcript_reads().is_empty(),
            "{notice}: {:?}",
            stub.methods()
        );
    }
}

#[tokio::test]
async fn a_transcript_read_that_failed_does_not_refuse_the_one_after_an_uncertain_answer() {
    let (mut app, session_id, stub) =
        app_on_stub_answering(settled_row, FirstContinue::Uncertain, Transcript::Refused).await;
    // An earlier read of this transcript, which the daemon refuses.
    app.trigger_focus_fetch_if_needed(session_id);
    assert!(
        !apply_the_transcript_read(&mut app).await,
        "a refused read changes nothing"
    );
    assert!(app.focus_fetch_inflight.is_empty());
    assert_eq!(stub.transcript_reads().len(), 1);

    let outcome = app.continue_session_outcome(session_id, "hello").await;

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    assert!(
        app.focus_fetch_inflight.contains(&session_id),
        "the earlier read's failure does not stand in the way of this one"
    );
    assert!(!apply_the_transcript_read(&mut app).await);
    stub.task.abort();
    assert_eq!(stub.transcript_reads().len(), 2, "{:?}", stub.methods());
    let rows = transcript_rows(&mut app, session_id);
    assert!(
        shows(&rows, SAID_BEFORE),
        "the transcript held is kept:\n{}",
        rows.join("\n")
    );
}

/// A one-session app whose first transcript read, the one the detail pane
/// starts when the operator opens the session, is in flight at the stub.
async fn app_with_a_transcript_read_in_flight(
    first_continue: FirstContinue,
    transcript: Transcript,
) -> (App, Uuid, Stub) {
    let (mut app, session_id, stub) =
        app_on_stub_answering(settled_row, first_continue, transcript).await;
    app.trigger_focus_fetch_if_needed(session_id);
    assert!(app.focus_fetch_inflight.contains(&session_id));
    stub.has_seen_transcript_reads(1).await;
    (app, session_id, stub)
}

#[tokio::test]
async fn a_read_held_open_across_an_uncertain_answer_is_followed_by_one_read_of_its_own() {
    let (mut app, session_id, stub) = app_with_a_transcript_read_in_flight(
        FirstContinue::Uncertain,
        Transcript::FirstHeldThenNothingNew,
    )
    .await;

    let started = std::time::Instant::now();
    let outcome = app.continue_session_outcome(session_id, "hello").await;
    let waited = started.elapsed();

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    assert!(
        waited < std::time::Duration::from_secs(2),
        "the key path came back after {waited:?} and waited for no transcript read"
    );
    assert_eq!(stub.own_methods(), ["ContinueSession", "GetSession"]);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        stub.transcript_reads().len(),
        1,
        "the read in flight is not doubled: {:?}",
        stub.methods()
    );

    // The read from before the attempt ends with nothing new: the transcript
    // on the screen is still the one from before the attempt.
    stub.let_the_held_read_go();
    assert!(
        !apply_the_transcript_read(&mut app).await,
        "the read from before the attempt brought no event"
    );
    let rows = transcript_rows(&mut app, session_id);
    assert!(shows(&rows, SAID_BEFORE), "{}", rows.join("\n"));
    assert!(!shows(&rows, SAID_AFTER), "{}", rows.join("\n"));

    // Its end started the read of the attempt's own.
    assert!(
        app.focus_fetch_inflight.contains(&session_id),
        "one more read is in flight once the first has ended"
    );
    assert!(
        apply_the_transcript_read(&mut app).await,
        "the second read brought the event the attempt wrote"
    );
    let rows = transcript_rows(&mut app, session_id);
    assert!(shows(&rows, SAID_BEFORE), "{}", rows.join("\n"));
    assert!(
        shows(&rows, SAID_AFTER),
        "the transcript shows what the attempt wrote:\n{}",
        rows.join("\n")
    );

    // Two reads in all, each on a connection of its own, and no third.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    stub.task.abort();
    let reads = stub.transcript_reads();
    assert_eq!(reads.len(), 2, "{:?}", stub.methods());
    assert_ne!(reads[1].0, 0, "not on the App's own connection");
    assert_ne!(reads[1].0, reads[0].0, "a connection of its own");
    assert_eq!(reads[1].1["params"]["session_id"], json!(session_id));
    assert_eq!(reads[1].1["params"]["since_sequence"], json!(1));
    assert!(app.focus_fetch_inflight.is_empty());
    assert!(app.transcript_reads_owed.is_empty());
    assert_eq!(stub.continue_keys().len(), 1, "nothing was sent again");
    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        [UNCERTAIN_LINE]
    );
}

#[tokio::test]
async fn two_uncertain_answers_during_one_read_give_one_more_read() {
    let (mut app, session_id, stub) = app_with_a_transcript_read_in_flight(
        FirstContinue::EachUncertain,
        Transcript::FirstHeldThenNothingNew,
    )
    .await;

    for text in ["hello", "hello again"] {
        let outcome = app.continue_session_outcome(session_id, text).await;
        assert_eq!(outcome, ContinueOutcome::Uncertain, "{text}");
    }
    assert_eq!(stub.continue_keys().len(), 2, "{:?}", stub.methods());
    assert_eq!(stub.transcript_reads().len(), 1, "{:?}", stub.methods());

    stub.let_the_held_read_go();
    assert!(!apply_the_transcript_read(&mut app).await);
    assert!(app.focus_fetch_inflight.contains(&session_id));
    assert!(apply_the_transcript_read(&mut app).await);
    let rows = transcript_rows(&mut app, session_id);
    assert!(shows(&rows, SAID_AFTER), "{}", rows.join("\n"));

    // The second read owes nothing: no third one follows it.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    stub.task.abort();
    assert_eq!(
        stub.transcript_reads().len(),
        2,
        "one more read, not one for each uncertain answer: {:?}",
        stub.methods()
    );
    assert!(app.focus_fetch_inflight.is_empty());
    assert!(app.transcript_reads_owed.is_empty());
}

#[tokio::test]
async fn a_held_read_that_ends_in_an_error_or_at_its_bound_still_gives_the_read_after_it() {
    let ways = [
        ("refused", Transcript::FirstHeldThenRefused),
        ("the 3 s bound", Transcript::FirstNeverAnsweredThenServed),
    ];
    for (name, transcript) in ways {
        let (mut app, session_id, stub) =
            app_with_a_transcript_read_in_flight(FirstContinue::Uncertain, transcript).await;

        let outcome = app.continue_session_outcome(session_id, "hello").await;
        assert_eq!(outcome, ContinueOutcome::Uncertain, "{name}");
        assert_eq!(stub.transcript_reads().len(), 1, "{name}");

        stub.let_the_held_read_go();
        assert!(
            !apply_the_transcript_read(&mut app).await,
            "{name}: a read that failed changes nothing"
        );
        assert!(
            app.focus_fetch_inflight.contains(&session_id),
            "{name}: the read after it is in flight"
        );
        assert!(apply_the_transcript_read(&mut app).await, "{name}");
        let rows = transcript_rows(&mut app, session_id);
        assert!(
            shows(&rows, SAID_AFTER),
            "{name}: the transcript shows what the attempt wrote:\n{}",
            rows.join("\n")
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        stub.task.abort();
        assert_eq!(
            stub.transcript_reads().len(),
            2,
            "{name}: {:?}",
            stub.methods()
        );
        assert!(app.transcript_reads_owed.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn a_read_in_flight_across_an_accepted_continue_is_followed_by_no_read() {
    let (mut app, session_id, stub) = app_with_a_transcript_read_in_flight(
        FirstContinue::Accepted,
        Transcript::FirstHeldThenNothingNew,
    )
    .await;

    let outcome = app.continue_session_outcome(session_id, "hello").await;
    assert_eq!(outcome, ContinueOutcome::Accepted);
    assert!(app.transcript_reads_owed.is_empty());

    stub.let_the_held_read_go();
    assert!(!apply_the_transcript_read(&mut app).await);
    assert!(
        app.focus_fetch_inflight.is_empty(),
        "no uncertain attempt, so no read follows the one that ended"
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    stub.task.abort();
    assert_eq!(stub.transcript_reads().len(), 1, "{:?}", stub.methods());
}

#[tokio::test]
async fn a_poll_read_in_flight_does_not_hold_back_the_read_after_an_uncertain_answer() {
    let (mut app, session_id, stub) = app_on_stub_answering(
        settled_row,
        FirstContinue::Uncertain,
        Transcript::FirstHeldThenNothingNew,
    )
    .await;
    // The background poll reads this session's transcript, and the stub holds
    // that read open. The poll sets neither of the focus fetch's marks.
    app.poll.batch_fetch_supported = false;
    app.poll_step(crate::poll_controller::PollPhase::FetchConversations {
        ids: vec![session_id],
        index: 0,
    })
    .await;
    stub.has_seen_transcript_reads(1).await;
    assert!(app.focus_fetch_inflight.is_empty());

    let outcome = app.continue_session_outcome(session_id, "hello").await;

    assert_eq!(outcome, ContinueOutcome::Uncertain);
    assert!(
        app.focus_fetch_inflight.contains(&session_id),
        "the read after the attempt starts at once, beside the poll's"
    );
    assert!(
        app.transcript_reads_owed.is_empty(),
        "so none is owed for later"
    );
    assert!(
        apply_the_transcript_read(&mut app).await,
        "it brought the event the attempt wrote while the poll's read is still held"
    );
    let rows = transcript_rows(&mut app, session_id);
    assert!(
        shows(&rows, SAID_AFTER),
        "the transcript shows what the attempt wrote:\n{}",
        rows.join("\n")
    );
    stub.task.abort();
    let reads = stub.transcript_reads();
    assert_eq!(reads.len(), 2, "{:?}", stub.methods());
    assert_ne!(
        reads[0].0, reads[1].0,
        "the poll's read and the one after the attempt"
    );
}
