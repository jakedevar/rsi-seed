//! An answer is bound to the publication of the question it answers: the
//! modal opens on one awaited `GetSession`, sends that answer's publication
//! id, and keeps what was typed until the daemon accepts the answer. Every
//! test runs over a stub socket; keys go through the production key path and
//! the lines are read from the notices and from a drawn screen.

use super::{DECLINE_RESPONSE, Reply, no_publication_line, send_response};
use crate::app::App;
use crate::client::DaemonClient;
use crate::types::OverlayState;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use rsi_common::types::{PendingQuestion, QuestionItem, QuestionOption};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

const PUBLICATION: &str = "0b0b0b0b-0000-4000-8000-00000000000b";
const NEWER_PUBLICATION: &str = "0c0c0c0c-0000-4000-8000-00000000000c";
const INVOCATION: &str = "0123abcd-4567-89ef-0123-456789abcdef";
const RECORDED_LINE: &str = "Attempt recorded; delivery unknown (invocation 0123abcd). Check the transcript before sending again.";
const CACHED_QUESTION: &str = "The cached question?";
const DAEMON_QUESTION: &str = "Which colour?";
const NEWER_QUESTION: &str = "Which size?";

fn id(text: &str) -> Uuid {
    text.parse().expect("a UUID")
}

fn pending(question: &str) -> PendingQuestion {
    PendingQuestion {
        questions: vec![QuestionItem {
            question: question.to_owned(),
            header: "Pick".to_owned(),
            options: vec![QuestionOption {
                label: "Teal".to_owned(),
                description: "a blue green".to_owned(),
            }],
            multi_select: false,
        }],
    }
}

/// What the stub does with one `AnswerQuestion`.
#[derive(Clone)]
enum Answer {
    Reply(Result<Value, Value>),
    /// Read the request and never answer it.
    Silent,
    /// Read the request and close the connection.
    Close,
}

fn refusal(code: &str) -> Answer {
    Answer::Reply(Err(json!({
        "code": -32602,
        "message": format!("{code}: refused by the stub"),
        "data": {"code": code, "detail": "refused by the stub"},
    })))
}

fn recorded(replayed: bool) -> Answer {
    Answer::Reply(Ok(json!({
        "invocation_id": INVOCATION, "delivery": "uncertain", "replayed": replayed,
    })))
}

/// The stub daemon and every request it saw, in order.
struct Stub {
    seen: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl Stub {
    /// The params of every request of `method`.
    fn params_of(&self, method: &str) -> Vec<Value> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .filter(|request| request["method"] == method)
            .map(|request| request["params"].clone())
            .collect()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The entry of `script` for the request numbered `index`; the last one
/// answers every later request.
fn scripted<T: Clone>(script: &[T], index: usize) -> T {
    script[index.min(script.len() - 1)].clone()
}

/// A one-session app whose cached row holds [`CACHED_QUESTION`].
fn waiting_app() -> (App, Uuid) {
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    app.sessions
        .get_mut(&session_id)
        .expect("session")
        .session
        .pending_question = Some(pending(CACHED_QUESTION));
    app.session_order = app.filtered_session_order.clone();
    (app, session_id)
}

/// The `GetSession` answer for the app's session: `question` as its pending
/// question, and `publication` under `pending_question_publication_id` (no
/// such key for `None`).
fn row(app: &App, session_id: Uuid, question: Option<&str>, publication: Option<Value>) -> Value {
    let mut session = app.sessions[&session_id].session.clone();
    session.pending_question = question.map(pending);
    let mut row = serde_json::to_value(&session).expect("session JSON");
    if let Some(publication) = publication {
        row["pending_question_publication_id"] = publication;
    }
    row
}

/// Connect `app` to a stub that serves every connection: the nth `GetSession`
/// answers the nth entry of `sessions`, the nth `AnswerQuestion` does the nth
/// entry of `answers`, and anything else is method-not-found.
async fn serve(app: &mut App, sessions: Vec<Result<Value, Value>>, answers: Vec<Answer>) -> Stub {
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = seen.clone();
    let counts = Arc::new(Mutex::new((0usize, 0usize)));
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("client");
            let (recorded, counts) = (recorded.clone(), counts.clone());
            let (sessions, answers) = (sessions.clone(), answers.clone());
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).expect("request JSON");
                    recorded.lock().expect("seen").push(request.clone());
                    let answer = match request["method"].as_str() {
                        Some("GetSession") => {
                            let mut counts = counts.lock().expect("counts");
                            counts.0 += 1;
                            Answer::Reply(scripted(&sessions, counts.0 - 1))
                        }
                        Some("AnswerQuestion") => {
                            let mut counts = counts.lock().expect("counts");
                            counts.1 += 1;
                            scripted(&answers, counts.1 - 1)
                        }
                        _ => Answer::Reply(Err(
                            json!({"code": -32601, "message": "Method not found"}),
                        )),
                    };
                    let mut response = json!({"jsonrpc": "2.0", "id": request["id"]});
                    match answer {
                        Answer::Reply(Ok(result)) => response["result"] = result,
                        Answer::Reply(Err(error)) => response["error"] = error,
                        Answer::Silent => continue,
                        Answer::Close => return,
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
    Stub {
        seen,
        task,
        _directory: directory,
    }
}

/// A connected app whose daemon holds [`DAEMON_QUESTION`] under
/// [`PUBLICATION`] and treats every answer as `answers` says.
async fn app_with_a_published_question(answers: Vec<Answer>) -> (App, Uuid, Stub) {
    let (mut app, session_id) = waiting_app();
    let published = row(
        &app,
        session_id,
        Some(DAEMON_QUESTION),
        Some(json!(PUBLICATION)),
    );
    let stub = serve(&mut app, vec![Ok(published)], answers).await;
    (app, session_id, stub)
}

async fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    crate::event::step_once(app, KeyEvent::new(code, modifiers)).await;
}

async fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        press(app, KeyCode::Char(ch), KeyModifiers::NONE).await;
    }
}

/// Open the modal with its own key, as the operator does.
async fn open_with_the_key(app: &mut App) {
    assert_eq!(super::question_modal_key(), "Space gq");
    type_text(app, " gq").await;
}

/// Open the modal, enter its text box and type `text`.
async fn open_and_type(app: &mut App, text: &str) {
    open_with_the_key(app).await;
    assert!(
        matches!(app.overlay, OverlayState::QuestionModal { .. }),
        "the modal is open: {:?}",
        notices(app)
    );
    press(app, KeyCode::Char('i'), KeyModifiers::NONE).await;
    type_text(app, text).await;
}

fn notices(app: &App) -> Vec<String> {
    crate::app::app_test_helpers::notification_texts(app)
}

/// The open modal's publication id, question text, typed lines and notice.
fn modal(app: &App) -> (Option<Uuid>, String, Vec<String>, Option<String>) {
    let OverlayState::QuestionModal {
        publication_id,
        questions,
        textarea,
        notice,
        ..
    } = &app.overlay
    else {
        panic!("the question modal is not open: {:?}", notices(app));
    };
    (
        *publication_id,
        questions[0].question.clone(),
        textarea.lines().to_vec(),
        notice.clone(),
    )
}

/// The whole screen after one full draw, one string per row.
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

/// The words inside the question modal's border, row after row, with every
/// run of blanks as one space: a wrapped line reads as it was written.
fn modal_words(rows: &[String]) -> String {
    let (top, title_at) = rows
        .iter()
        .enumerate()
        .find_map(|(y, row)| Some((y, row.find(" Question ")?)))
        .expect("the modal's title");
    let left = rows[top][..title_at].chars().count() - 1;
    let width = rows[top]
        .chars()
        .skip(left)
        .position(|cell| cell == '┐')
        .expect("the modal's right corner");
    rows[top + 1..]
        .iter()
        .take_while(|row| row.chars().nth(left) == Some('│'))
        .map(|row| {
            row.chars()
                .skip(left + 1)
                .take(width - 1)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[tokio::test]
async fn the_modal_is_bound_by_one_read_and_the_answer_carries_exactly_three_fields() {
    let (mut app, session_id, stub) = app_with_a_published_question(vec![recorded(false)]).await;

    open_and_type(&mut app, "teal").await;
    assert_eq!(
        stub.params_of("GetSession"),
        [json!({"session_id": session_id})],
        "one read at open"
    );
    let (publication_id, question, typed, notice) = modal(&app);
    assert_eq!(publication_id, Some(id(PUBLICATION)));
    assert_eq!(
        question, DAEMON_QUESTION,
        "the read's question, not the row's"
    );
    assert_eq!(typed, ["teal"]);
    assert_eq!(notice, None);
    let words = modal_words(&screen(&mut app, (100, 30)));
    assert!(words.contains(DAEMON_QUESTION), "{words}");
    assert!(words.contains("teal"), "{words}");

    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
    assert_eq!(
        stub.params_of("AnswerQuestion"),
        [json!({
            "session_id": session_id,
            "response_text": "teal",
            "publication_id": PUBLICATION,
        })]
    );
    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(
        notices(&app)
            .iter()
            .filter(|text| *text == RECORDED_LINE)
            .count(),
        1,
        "{:?}",
        notices(&app)
    );
    let top = screen(&mut app, (100, 30)).remove(0);
    assert!(
        top.contains("Attempt recorded; delivery unknown (invocation 0123abcd)."),
        "{top}"
    );
}

#[tokio::test]
async fn a_replayed_answer_closes_the_modal_and_is_shown_once() {
    let (mut app, _, stub) = app_with_a_published_question(vec![recorded(true)]).await;
    open_and_type(&mut app, "teal").await;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(stub.params_of("AnswerQuestion").len(), 1);
    assert_eq!(
        notices(&app),
        [RECORDED_LINE],
        "one line, as for a first answer"
    );
}

#[tokio::test]
async fn a_null_reply_closes_the_modal_and_shows_no_line() {
    let (mut app, _, stub) =
        app_with_a_published_question(vec![Answer::Reply(Ok(Value::Null))]).await;
    open_and_type(&mut app, "teal").await;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(stub.params_of("AnswerQuestion").len(), 1);
    assert_eq!(notices(&app), Vec::<String>::new());
}

#[tokio::test]
async fn a_question_without_a_publication_is_shown_and_nothing_can_be_sent() {
    for publication in [Some(Value::Null), None] {
        let (mut app, session_id) = waiting_app();
        let unbound = row(&app, session_id, Some(DAEMON_QUESTION), publication);
        let stub = serve(&mut app, vec![Ok(unbound)], vec![recorded(false)]).await;

        open_and_type(&mut app, "teal").await;
        let (publication_id, question, typed, _) = modal(&app);
        assert_eq!(publication_id, None);
        assert_eq!(question, DAEMON_QUESTION);
        assert_eq!(typed, ["teal"]);

        assert_eq!(
            no_publication_line(),
            "Answering is off: the daemon named no publication for this question, so an answer cannot be tied to it and nothing is sent. Esc closes; Space gq reads the question again."
        );
        for size in [(100, 30), (80, 24)] {
            let words = modal_words(&screen(&mut app, size));
            assert!(words.contains(DAEMON_QUESTION), "{size:?}: {words}");
            assert!(words.contains(&no_publication_line()), "{size:?}: {words}");
        }

        // Enter and Ctrl+Enter from the text box, then decline from normal mode.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL).await;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Char('d'), KeyModifiers::NONE).await;
        assert_eq!(stub.params_of("AnswerQuestion"), Vec::<Value>::new());
        assert_eq!(modal(&app).2, ["teal"], "the modal is still open");
        let words = modal_words(&screen(&mut app, (80, 24)));
        assert!(words.contains("Answering is off · Esc dismiss"), "{words}");
    }
}

#[tokio::test]
async fn a_failed_read_at_open_shows_a_line_and_opens_nothing() {
    let (mut app, _) = waiting_app();
    let stub = serve(
        &mut app,
        vec![Err(json!({"code": -32000, "message": "read refused"}))],
        vec![recorded(false)],
    )
    .await;

    open_with_the_key(&mut app).await;
    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(stub.params_of("GetSession").len(), 1);
    assert_eq!(
        notices(&app),
        [
            "Question not opened: the session could not be read (RPC error (-32000): read refused). Nothing was sent; press Space gq to try again."
        ]
    );
    assert_eq!(stub.params_of("AnswerQuestion"), Vec::<Value>::new());
}

#[tokio::test]
async fn a_session_whose_question_is_gone_opens_nothing() {
    let (mut app, session_id) = waiting_app();
    let answered = row(&app, session_id, None, Some(Value::Null));
    let _stub = serve(&mut app, vec![Ok(answered)], vec![recorded(false)]).await;

    open_with_the_key(&mut app).await;
    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(notices(&app), ["No pending question for this session"]);
    assert_eq!(
        app.sessions[&session_id].session.pending_question, None,
        "the row follows the read"
    );
}

#[tokio::test]
async fn each_refusal_shows_its_own_line_and_keeps_the_modal_and_the_text() {
    let refusals = [
        (
            "question_publication_required",
            "Answer not sent: the daemon takes an answer only with the question's publication id. Close with Esc and press Space gq to read the question again.",
        ),
        (
            "answer_too_large",
            "Answer not sent: it is too large for the daemon. Shorten it and send again.",
        ),
        (
            "session_turn_active",
            "Answer not sent: the session is running a turn. Wait for the turn to end, then send again.",
        ),
        (
            "startup_recovery_preserved",
            "Answer not sent: the session is held for recovery. Interrupt the session to recover it, then send again.",
        ),
        (
            "session_waiting_approval",
            "Answer not sent: the session waits for an approval, not for this answer. Decide the approval first, then send again.",
        ),
    ];
    for (code, line) in refusals {
        let (mut app, _, stub) =
            app_with_a_published_question(vec![refusal(code), recorded(false)]).await;
        open_and_type(&mut app, "teal").await;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

        let (publication_id, question, typed, notice) = modal(&app);
        assert_eq!(publication_id, Some(id(PUBLICATION)), "{code}");
        assert_eq!(question, DAEMON_QUESTION, "{code}");
        assert_eq!(typed, ["teal"], "{code}: the typed text stays");
        assert_eq!(notice.as_deref(), Some(line), "{code}");
        assert_eq!(notices(&app), [line], "{code}");
        assert_eq!(
            stub.params_of("GetSession").len(),
            1,
            "{code}: no second read"
        );
        for size in [(100, 30), (80, 24)] {
            let words = modal_words(&screen(&mut app, size));
            assert!(words.contains(line), "{code} {size:?}: {words}");
            assert!(words.contains("teal"), "{code} {size:?}: {words}");
        }

        // The operator edits what they typed and sends it again.
        type_text(&mut app, "!").await;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
        let sent = stub.params_of("AnswerQuestion");
        assert_eq!(sent.len(), 2, "{code}");
        assert_eq!(sent[1]["response_text"], "teal!", "{code}");
        assert_eq!(sent[1]["publication_id"], PUBLICATION, "{code}");
        assert!(matches!(app.overlay, OverlayState::None), "{code}");
    }
}

#[tokio::test]
async fn a_stale_or_unpublished_question_reads_the_session_again_and_the_modal_follows_it() {
    let causes = [
        (
            "question_publication_stale",
            "this question was replaced by a newer one",
        ),
        (
            "question_not_published",
            "the daemon holds no published question for it",
        ),
    ];
    for (code, cause) in causes {
        let (mut app, session_id) = waiting_app();
        let first = row(
            &app,
            session_id,
            Some(DAEMON_QUESTION),
            Some(json!(PUBLICATION)),
        );
        let newer = row(
            &app,
            session_id,
            Some(NEWER_QUESTION),
            Some(json!(NEWER_PUBLICATION)),
        );
        let stub = serve(
            &mut app,
            vec![Ok(first), Ok(newer)],
            vec![refusal(code), recorded(false)],
        )
        .await;
        open_and_type(&mut app, "teal").await;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

        let line = format!(
            "Answer not sent: {cause}. The question shown now is the session's current one and your text is kept; check it, then send again."
        );
        assert_eq!(stub.params_of("GetSession").len(), 2, "{code}: read again");
        let (publication_id, question, typed, notice) = modal(&app);
        assert_eq!(publication_id, Some(id(NEWER_PUBLICATION)), "{code}");
        assert_eq!(question, NEWER_QUESTION, "{code}");
        assert_eq!(typed, ["teal"], "{code}");
        assert_eq!(notice.as_deref(), Some(line.as_str()), "{code}");
        assert_eq!(notices(&app), [line.as_str()], "{code}");
        for size in [(100, 30), (80, 24)] {
            let words = modal_words(&screen(&mut app, size));
            assert!(words.contains(NEWER_QUESTION), "{code} {size:?}: {words}");
            assert!(words.contains(&line), "{code} {size:?}: {words}");
        }

        // The resend answers the publication the modal is bound to now.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
        let sent = stub.params_of("AnswerQuestion");
        assert_eq!(sent[0]["publication_id"], PUBLICATION, "{code}");
        assert_eq!(sent[1]["publication_id"], NEWER_PUBLICATION, "{code}");
        assert_eq!(sent[1]["response_text"], "teal", "{code}");
        assert!(matches!(app.overlay, OverlayState::None), "{code}");
    }
}

#[tokio::test]
async fn a_stale_question_with_no_question_after_it_closes_the_modal_and_says_so() {
    let (mut app, session_id) = waiting_app();
    let first = row(
        &app,
        session_id,
        Some(DAEMON_QUESTION),
        Some(json!(PUBLICATION)),
    );
    let none = row(&app, session_id, None, Some(Value::Null));
    let stub = serve(
        &mut app,
        vec![Ok(first), Ok(none)],
        vec![refusal("question_publication_stale")],
    )
    .await;
    open_and_type(&mut app, "teal").await;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(stub.params_of("GetSession").len(), 2);
    assert_eq!(
        notices(&app),
        [
            "Answer not sent: this question was replaced by a newer one, and the session has no open question now. The question was closed."
        ]
    );
}

#[tokio::test]
async fn a_stale_question_whose_session_cannot_be_read_again_keeps_the_modal_and_the_text() {
    let (mut app, session_id) = waiting_app();
    let first = row(
        &app,
        session_id,
        Some(DAEMON_QUESTION),
        Some(json!(PUBLICATION)),
    );
    let _stub = serve(
        &mut app,
        vec![
            Ok(first),
            Err(json!({"code": -32000, "message": "read refused"})),
        ],
        vec![refusal("question_not_published")],
    )
    .await;
    open_and_type(&mut app, "teal").await;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

    let line = "Answer not sent: the daemon holds no published question for it. The session could not be read again (RPC error (-32000): read refused); close with Esc and press Space gq to open its question.";
    let (publication_id, question, typed, notice) = modal(&app);
    assert_eq!(publication_id, Some(id(PUBLICATION)));
    assert_eq!(question, DAEMON_QUESTION);
    assert_eq!(typed, ["teal"]);
    assert_eq!(notice.as_deref(), Some(line));
    assert_eq!(notices(&app), [line]);
}

#[tokio::test]
async fn a_lost_reply_keeps_the_modal_and_the_text_and_is_not_sent_again_by_itself() {
    let (mut app, _, stub) =
        app_with_a_published_question(vec![Answer::Close, recorded(true)]).await;
    open_and_type(&mut app, "teal").await;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

    let line = "Answer not confirmed: Connection closed by daemon. It may or may not have arrived; check the transcript before sending again.";
    let (publication_id, _, typed, notice) = modal(&app);
    assert_eq!(publication_id, Some(id(PUBLICATION)));
    assert_eq!(typed, ["teal"]);
    assert_eq!(notice.as_deref(), Some(line));
    assert!(
        notices(&app).contains(&line.to_owned()),
        "{:?}",
        notices(&app)
    );
    assert_eq!(
        stub.params_of("AnswerQuestion").len(),
        1,
        "a request whose reply was lost is not sent again by the client"
    );

    // The operator's own resend carries the same publication id.
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
    let sent = stub.params_of("AnswerQuestion");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
    assert!(matches!(app.overlay, OverlayState::None));
    assert!(
        notices(&app).contains(&RECORDED_LINE.to_owned()),
        "{:?}",
        notices(&app)
    );
}

#[tokio::test]
async fn a_reply_that_does_not_come_in_time_keeps_the_modal_and_the_text() {
    let (mut app, _, stub) = app_with_a_published_question(vec![Answer::Silent]).await;
    open_and_type(&mut app, "teal").await;

    send_response(
        &mut app,
        Reply::Answer,
        "teal".to_owned(),
        std::time::Duration::from_millis(50),
    )
    .await;

    let line = "Answer not confirmed: no reply from the daemon in 0 s. It may or may not have arrived; check the transcript before sending again.";
    let (publication_id, _, typed, notice) = modal(&app);
    assert_eq!(publication_id, Some(id(PUBLICATION)));
    assert_eq!(typed, ["teal"]);
    assert_eq!(notice.as_deref(), Some(line));
    assert_eq!(notices(&app), [line]);
    assert_eq!(stub.params_of("AnswerQuestion").len(), 1);
}

#[tokio::test]
async fn an_answer_typed_while_not_connected_stays_in_the_modal() {
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    super::show_question_modal(
        &mut app,
        session_id,
        pending(DAEMON_QUESTION).questions,
        Some(id(PUBLICATION)),
    );
    press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE).await;
    type_text(&mut app, "teal").await;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

    let line = "Answer not sent: not connected to the daemon. Your text is kept; send again once the terminal is connected.";
    let (_, _, typed, notice) = modal(&app);
    assert_eq!(typed, ["teal"]);
    assert_eq!(notice.as_deref(), Some(line));
    assert_eq!(notices(&app), [line]);
}

#[tokio::test]
async fn a_decline_is_bound_and_refused_like_an_answer() {
    let (mut app, session_id, stub) =
        app_with_a_published_question(vec![refusal("session_turn_active"), recorded(false)]).await;
    open_and_type(&mut app, "teal").await;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    press(&mut app, KeyCode::Char('d'), KeyModifiers::NONE).await;

    let line = "Decline not sent: the session is running a turn. Wait for the turn to end, then send again.";
    assert_eq!(
        stub.params_of("AnswerQuestion"),
        [json!({
            "session_id": session_id,
            "response_text": DECLINE_RESPONSE,
            "publication_id": PUBLICATION,
        })]
    );
    let (_, _, typed, notice) = modal(&app);
    assert_eq!(
        typed,
        ["teal"],
        "the typed text stays after a refused decline"
    );
    assert_eq!(notice.as_deref(), Some(line));
    assert_eq!(notices(&app), [line]);

    press(&mut app, KeyCode::Char('d'), KeyModifiers::NONE).await;
    assert_eq!(stub.params_of("AnswerQuestion").len(), 2);
    assert!(matches!(app.overlay, OverlayState::None));
    assert!(
        notices(&app).contains(&RECORDED_LINE.to_owned()),
        "{:?}",
        notices(&app)
    );
}

#[tokio::test]
async fn an_error_the_terminal_does_not_know_keeps_the_modal_and_the_old_line() {
    let other = Answer::Reply(Err(json!({"code": -32000, "message": "refused by test"})));
    let (mut app, _, _stub) = app_with_a_published_question(vec![other]).await;
    open_and_type(&mut app, "teal").await;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;

    let line = "Failed to answer: RPC error (-32000): refused by test";
    let (_, _, typed, notice) = modal(&app);
    assert_eq!(typed, ["teal"]);
    assert_eq!(notice.as_deref(), Some(line));
    assert_eq!(notices(&app), [line]);
}

#[tokio::test]
async fn a_pushed_question_opens_the_modal_through_the_same_bound_read() {
    let (mut app, session_id, stub) = app_with_a_published_question(vec![recorded(false)]).await;
    app.settings.auto_open_question_modal = true;
    app.sessions
        .get_mut(&session_id)
        .expect("session")
        .session
        .pending_question = None;

    let event = rsi_common::rpc::BusEvent {
        event_type: "session_question_raised".to_string(),
        timestamp: chrono::Utc::now(),
        data: json!({"session_id": session_id, "question": pending(CACHED_QUESTION)}),
    };
    assert!(app.apply_push_event(event));
    // What the event loop does after it applied a pushed event.
    for action in std::mem::take(&mut app.pending_lc_actions) {
        crate::action_handler::dispatch_lc_action(&mut app, action).await;
    }

    assert_eq!(stub.params_of("GetSession").len(), 1);
    let (publication_id, question, _, _) = modal(&app);
    assert_eq!(publication_id, Some(id(PUBLICATION)));
    assert_eq!(
        question, DAEMON_QUESTION,
        "the read's question, not the event's"
    );
}
