//! #1380 STEP 8: what the family cases share.
//!
//! A family case checks one family of daemon methods from the terminal's side:
//! it opens the family's screens, performs the family's actions as an operator
//! does (through the terminal's keys and commands), and then asserts what the
//! terminal shows and what the daemon holds, read through the harness client.
//! Each case is written from what the terminal SENDS and EXPECTS; the old
//! daemon is the reference (TERMINAL-LANE.md, "STEP 8"). Against a daemon that
//! does not serve a method, a case fails ONLY on that method and names it.
//!
//! The shape (`run_family_case`):
//! 1. the gate (`RSI_E2E=1`), then `E2eHarness::for_first_daemon`, the first
//!    daemon's start, the terminal through `spawn_tui` (an empty environment),
//!    the first-start prompt, and the fence set to `off` through the
//!    terminal's own Settings row (the case launches sessions);
//! 2. a preflight: when `GetDaemonCapabilities` carries `served_methods`, the
//!    family methods it does not name are listed before the walk; when it does
//!    not, the case says so and walks anyway;
//! 3. the walk: every step is recorded (`Recorder`) and the case fails at the
//!    end with the whole list, in the shape of `every_screen.rs`;
//! 4. a refusal classifier: a daemon answer of JSON-RPC -32601 (the code the
//!    daemon's `respond` gives an unknown method, message `Method not found:
//!    <Method>`) and the terminal's one line `This daemon does not support
//!    <words>.` both become `Unserved(<Method>)`; everything else is a real
//!    failure;
//! 5. a verdict: green only when every step passed. A case with no failed step
//!    whose misses are all unserved methods says so, so that "the core lacks
//!    X" can be told from "the terminal or the core is wrong".
//!
//! The daemon, its scratch root, its stand-in provider and the terminal come
//! from the first daemon's helpers, as do the fence and list controls.
//!
//! Gated like every other case (`RSI_E2E=1`); compiled and never run by the
//! terminal lane.
pub(super) use super::first_daemon::select_row;
use super::first_daemon::{
    Evidence, FirstDaemon, answer_first_start_prompt, close_terminal, list_rows, press,
    set_fence_off_in_settings, spawn_tui, start_first_daemon, stop_first_daemon, type_text,
    visible, wait_until_serving,
};
use super::*;
use rsi::client::ClientError;
use rsi::notification_stream::NotificationStreamLoss;
use rsi_common::types::Session;
use std::future::Future;
use std::pin::Pin;
use std::result::Result;

/// How long a step waits for the terminal or the daemon.
pub(super) const WINDOW: Duration = Duration::from_secs(20);
/// The pause after an Escape before the next key: a key sent right behind an
/// Escape is read as an Alt chord.
const KEY_GAP: Duration = Duration::from_millis(400);
/// What the main view shows at rest.
pub(super) const MAIN_MARKER: &str = "All projects / Sessions";
/// The start of the terminal's one line for an unserved method.
const UNSERVED_PREFIX: &str = "This daemon does not support ";

// ---------------------------------------------------------------------------
// Outcomes, the recorder and the verdict
// ---------------------------------------------------------------------------

/// What one step turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The step did what it should; the text says what was seen.
    Passed(String),
    /// The daemon (or a field of its answer) is not served; the names are the
    /// methods, or `Method.field` for a field of an answer.
    Unserved(Vec<String>, String),
    /// Not run because an earlier step it needs did not pass.
    Skipped(String, Vec<String>),
    /// Cannot run with the stand-in provider as it is.
    Blocked(String),
    /// The terminal or the daemon is wrong.
    Failed(String),
}

/// What went wrong in a step, before it is classified.
#[derive(Debug)]
pub(super) enum Fault {
    /// The harness client's call failed.
    Client(ClientError),
    /// The terminal showed its one line for an unserved method, or the case
    /// concluded that a method is not served.
    Unserved(Vec<String>, String),
    /// Anything else.
    Failed(String),
}

impl From<ClientError> for Fault {
    fn from(error: ClientError) -> Self {
        Self::Client(error)
    }
}

impl From<NotificationStreamLoss> for Fault {
    fn from(loss: NotificationStreamLoss) -> Self {
        // Only the -32601 acknowledgement is translated to this exact
        // line. Capacity refusals, failed connections and EOF stay red.
        if let NotificationStreamLoss::Refused(reason) = &loss
            && *reason == rsi::client::unsupported_feature_line("Subscribe")
        {
            return Self::Unserved(vec!["Subscribe".to_string()], loss.message());
        }
        Self::Failed(loss.message())
    }
}

impl From<Box<dyn Error + Send + Sync>> for Fault {
    fn from(error: Box<dyn Error + Send + Sync>) -> Self {
        Self::Failed(error.to_string())
    }
}

impl Fault {
    pub(super) fn failed(text: impl Into<String>) -> Self {
        Self::Failed(text.into())
    }
}

/// How a daemon answer reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Refusal {
    Unserved(String),
    Real(String),
}

/// A daemon answer of -32601 names the method it did not find (the client puts
/// the method into the message); every other error is a real failure.
pub(super) fn classify_client_error(error: &ClientError) -> Refusal {
    let ClientError::Rpc { code, message, .. } = error else {
        return Refusal::Real(error.to_string());
    };
    if *code != rsi_common::rpc::METHOD_NOT_FOUND {
        return Refusal::Real(error.to_string());
    }
    let method = message
        .strip_prefix("Method not found: ")
        .unwrap_or_default()
        .trim();
    if method.is_empty() {
        return Refusal::Real(format!("method not found, no method named: {message}"));
    }
    Refusal::Unserved(method.to_string())
}

fn capitalised(word: &str) -> String {
    let mut letters = word.chars();
    let Some(first) = letters.next() else {
        return String::new();
    };
    first.to_uppercase().chain(letters).collect()
}

/// The method behind the words of the terminal's one line (`list archived
/// sessions` is `ListArchivedSessions`).
fn method_of_words(words: &str) -> Option<String> {
    let method: String = words.split_whitespace().map(capitalised).collect();
    (!method.is_empty()).then_some(method)
}

/// Every method the screen's `This daemon does not support ...` lines name. A
/// line a settings field refusal makes (`... support changing <words>.`) is
/// named `setting <words>`. A sentence a line break cut short is read as far as
/// it is visible.
pub(super) fn unserved_in_screen(screen: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in screen.lines() {
        let mut rest = line;
        while let Some(at) = rest.find(UNSERVED_PREFIX) {
            let tail = &rest[at + UNSERVED_PREFIX.len()..];
            let end = tail.find('.').unwrap_or(tail.len());
            let words = &tail[..end];
            rest = &tail[end..];
            let name = match words.strip_prefix("changing ") {
                Some(field) => Some(format!("setting {field}")),
                None => method_of_words(words),
            };
            found.extend(name);
        }
    }
    found
}

#[derive(Debug, Clone)]
pub(super) struct StepRecord {
    pub(super) id: String,
    pub(super) outcome: Outcome,
}

/// What the whole case came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Every step passed.
    Green,
    /// No step failed; these methods are not served (and these steps could not
    /// run for the stand-in).
    OnlyUnserved(Vec<String>, Vec<String>),
    /// Every step ran, none failed, none was unserved, but these could not run
    /// with the stand-in provider as it is.
    Incomplete(Vec<String>),
    /// These steps failed: the terminal or the daemon is wrong.
    Failed(Vec<String>),
}

/// Every step of a case, in order.
#[derive(Debug, Default)]
pub(super) struct Recorder {
    steps: Vec<StepRecord>,
    notes: Vec<String>,
}

impl Recorder {
    fn push(&mut self, id: &str, outcome: Outcome) {
        self.steps.push(StepRecord {
            id: id.to_string(),
            outcome,
        });
    }

    pub(super) fn passed(&mut self, id: &str, detail: impl Into<String>) {
        self.push(id, Outcome::Passed(detail.into()));
    }

    pub(super) fn failed(&mut self, id: &str, why: impl Into<String>) {
        self.push(id, Outcome::Failed(why.into()));
    }

    pub(super) fn blocked(&mut self, id: &str, why: impl Into<String>) {
        self.push(id, Outcome::Blocked(why.into()));
    }

    /// A line for the report that is not a step.
    pub(super) fn note(&mut self, text: impl Into<String>) {
        self.notes.push(text.into());
    }

    /// Record the result of one step: a pass, an unserved method or a failure.
    pub(super) fn record(&mut self, id: &str, result: Result<String, Fault>) {
        let outcome = match result {
            Ok(detail) => Outcome::Passed(detail),
            Err(Fault::Unserved(methods, detail)) => Outcome::Unserved(methods, detail),
            Err(Fault::Failed(why)) => Outcome::Failed(why),
            Err(Fault::Client(error)) => match classify_client_error(&error) {
                Refusal::Unserved(method) => {
                    Outcome::Unserved(vec![method], format!("the daemon answered: {error}"))
                }
                Refusal::Real(why) => Outcome::Failed(why),
            },
        };
        self.push(id, outcome);
    }

    /// Record a step that needs the step `needed`. When that step did not
    /// pass the step is skipped (carrying the methods that one lacked) and
    /// `true` is returned: the caller does not run it.
    pub(super) fn skip_unless_passed(&mut self, id: &str, needed: &str) -> bool {
        let Some(earlier) = self.steps.iter().find(|step| step.id == needed) else {
            self.push(
                id,
                Outcome::Skipped(format!("{needed} (never run)"), Vec::new()),
            );
            return true;
        };
        let methods = match &earlier.outcome {
            Outcome::Passed(_) => return false,
            Outcome::Unserved(methods, _) => methods.clone(),
            Outcome::Skipped(_, methods) => methods.clone(),
            Outcome::Blocked(_) | Outcome::Failed(_) => Vec::new(),
        };
        self.push(id, Outcome::Skipped(needed.to_string(), methods));
        true
    }

    /// The methods the case found unserved, each once, in the order met.
    pub(super) fn unserved_methods(&self) -> Vec<String> {
        let mut methods: Vec<String> = Vec::new();
        for step in &self.steps {
            let named = match &step.outcome {
                Outcome::Unserved(named, _) | Outcome::Skipped(_, named) => named,
                _ => continue,
            };
            for method in named {
                if !methods.contains(method) {
                    methods.push(method.clone());
                }
            }
        }
        methods
    }

    pub(super) fn verdict(&self) -> Verdict {
        let mut failed = Vec::new();
        let mut blocked = Vec::new();
        let mut any_unserved = false;
        for step in &self.steps {
            match &step.outcome {
                Outcome::Passed(_) => {}
                Outcome::Failed(_) => failed.push(step.id.clone()),
                Outcome::Blocked(_) => blocked.push(step.id.clone()),
                Outcome::Unserved(..) => any_unserved = true,
                // A step skipped for an unserved method is that method's
                // miss; one skipped for any other reason is a failure of the
                // walk.
                Outcome::Skipped(_, methods) if methods.is_empty() => failed.push(step.id.clone()),
                Outcome::Skipped(..) => any_unserved = true,
            }
        }
        if !failed.is_empty() {
            return Verdict::Failed(failed);
        }
        if any_unserved {
            return Verdict::OnlyUnserved(self.unserved_methods(), blocked);
        }
        if !blocked.is_empty() {
            return Verdict::Incomplete(blocked);
        }
        Verdict::Green
    }

    /// The report a person reads: one line per step, the notes, the verdict.
    pub(super) fn report(&self, case: &str) -> String {
        let mut text = format!("family case {case}\n\n");
        for step in &self.steps {
            let (word, detail) = match &step.outcome {
                Outcome::Passed(detail) => ("PASSED", detail.clone()),
                Outcome::Unserved(methods, detail) => {
                    ("UNSERVED", format!("{}: {detail}", methods.join(", ")))
                }
                Outcome::Skipped(needed, methods) => (
                    "SKIPPED",
                    format!("needs {needed}; lacks {}", methods.join(", ")),
                ),
                Outcome::Blocked(why) => ("BLOCKED", why.clone()),
                Outcome::Failed(why) => ("FAILED", why.clone()),
            };
            let detail = detail.replace('\n', " | ");
            text.push_str(&format!("{:<44} {word:<9} {detail}\n", step.id));
        }
        for note in &self.notes {
            text.push_str(&format!("note: {}\n", note.replace('\n', " | ")));
        }
        text.push('\n');
        text.push_str(&match self.verdict() {
            Verdict::Green => "VERDICT: green, every step passed\n".to_string(),
            Verdict::OnlyUnserved(methods, blocked) => format!(
                "VERDICT: ONLY UNSERVED, no step failed. The daemon does not serve: {}.{}\n",
                methods.join(", "),
                if blocked.is_empty() {
                    String::new()
                } else {
                    format!(" Steps blocked for the stand-in: {}.", blocked.join(", "))
                }
            ),
            Verdict::Incomplete(blocked) => format!(
                "VERDICT: INCOMPLETE, no step failed; blocked for the stand-in provider: {}\n",
                blocked.join(", ")
            ),
            Verdict::Failed(failed) => format!(
                "VERDICT: FAILED, the terminal or the daemon is wrong in: {}\n",
                failed.join(", ")
            ),
        });
        text
    }
}

// ---------------------------------------------------------------------------
// The pure tests (no process, no connection: they need no gate)
// ---------------------------------------------------------------------------

#[test]
fn the_classifier_reads_method_not_found_by_code_and_names_the_method() {
    let missing = ClientError::Rpc {
        code: rsi_common::rpc::METHOD_NOT_FOUND,
        message: "Method not found: ListSessionChildren".to_string(),
        data: None,
    };
    assert_eq!(
        classify_client_error(&missing),
        Refusal::Unserved("ListSessionChildren".to_string())
    );
    let invalid = ClientError::Rpc {
        code: rsi_common::rpc::INVALID_PARAMS,
        message: "Method not found: ListSessionChildren".to_string(),
        data: None,
    };
    assert!(matches!(classify_client_error(&invalid), Refusal::Real(_)));
    let nameless = ClientError::Rpc {
        code: rsi_common::rpc::METHOD_NOT_FOUND,
        message: "no".to_string(),
        data: None,
    };
    assert!(matches!(classify_client_error(&nameless), Refusal::Real(_)));
    assert!(matches!(
        classify_client_error(&ClientError::NotConnected),
        Refusal::Real(_)
    ));
}

#[test]
fn the_classifier_reads_the_terminals_one_line_into_a_method() {
    let screen = "Archive failed: This daemon does not support archive session.\n\
        body text This daemon does not support list deleted sessions. and more\n\
        Failed: This daemon does not support changing worker fs isolation.\n\
        A line with nothing in it.";
    assert_eq!(
        unserved_in_screen(screen),
        vec![
            "ArchiveSession".to_string(),
            "ListDeletedSessions".to_string(),
            "setting worker fs isolation".to_string(),
        ]
    );
    assert!(unserved_in_screen("RPC error (-32602): bad").is_empty());

    let missing = "This daemon does not support subscribe.";
    assert!(matches!(
        Fault::from(NotificationStreamLoss::Refused(missing.into())),
        Fault::Unserved(methods, _) if methods == ["Subscribe"]
    ));
    for loss in [
        NotificationStreamLoss::Connect(missing.into()),
        NotificationStreamLoss::Refused("RPC error (-32603): busy".into()),
        NotificationStreamLoss::EstablishedEof,
    ] {
        assert!(matches!(Fault::from(loss), Fault::Failed(_)));
    }
}

#[test]
fn the_verdict_tells_unserved_from_wrong_and_green_needs_every_step() {
    let mut steps = Recorder::default();
    steps.passed("a", "ok");
    assert_eq!(steps.verdict(), Verdict::Green);

    steps.record(
        "b",
        Err(Fault::Client(ClientError::Rpc {
            code: rsi_common::rpc::METHOD_NOT_FOUND,
            message: "Method not found: CreateProject".to_string(),
            data: None,
        })),
    );
    assert!(steps.skip_unless_passed("c", "b"));
    assert!(!steps.skip_unless_passed("d", "a"));
    assert_eq!(
        steps.verdict(),
        Verdict::OnlyUnserved(vec!["CreateProject".to_string()], Vec::new())
    );

    steps.blocked("e", "no question");
    steps.failed("f", "the screen is wrong");
    assert_eq!(steps.verdict(), Verdict::Failed(vec!["f".to_string()]));

    let mut blocked_only = Recorder::default();
    blocked_only.passed("a", "ok");
    blocked_only.blocked("b", "needs a question");
    assert_eq!(
        blocked_only.verdict(),
        Verdict::Incomplete(vec!["b".to_string()])
    );
    assert!(blocked_only.report("x").contains("INCOMPLETE"));
}

// ---------------------------------------------------------------------------
// The case: one terminal, one daemon, one harness client
// ---------------------------------------------------------------------------

/// What a walk gets: the terminal, the harness client, the first daemon's
/// directories, the evidence and the recorder.
pub(super) struct Case {
    pub(super) term: Terminal,
    pub(super) client: DaemonClient,
    pub(super) daemon: FirstDaemon,
    pub(super) evidence: Evidence,
    pub(super) steps: Recorder,
    pub(super) socket: PathBuf,
    /// Private HOME and TMPDIR for the terminal.
    pub(super) terminal_home: PathBuf,
    /// What `GetDaemonCapabilities` answered, when it answered.
    pub(super) capabilities: Option<rsi_common::rpc::DaemonCapabilities>,
}

/// A walk of one family, boxed so that every case has the same type.
pub(super) type Walk =
    for<'a> fn(&'a mut Case) -> Pin<Box<dyn Future<Output = E2eResult<()>> + 'a>>;

impl Case {
    /// Whether the daemon sent a `served_methods` list.
    pub(super) fn list_present(&self) -> bool {
        rsi::served_methods::method_listed(&self.socket, "GetDaemonCapabilities").is_some()
    }

    /// Whether the list names `method`; `None` without a list.
    pub(super) fn listed(&self, method: &str) -> Option<bool> {
        rsi::served_methods::method_listed(&self.socket, method)
    }

    /// The stand-in provider holds a turn whose prompt has `FAKE_CLAUDE_HOLD`
    /// until this file appears beside it.
    pub(super) fn release_file(&self) -> &Path {
        &self.daemon.release
    }

    pub(super) async fn screen(&self) -> String {
        self.term.screen().await.text()
    }

    /// Keep the screen as it stands and return its text.
    pub(super) async fn shot(&mut self, name: &str) -> E2eResult<String> {
        let text = self.term.screen().await.text();
        self.evidence.screen_text(name, &text)?;
        Ok(text)
    }

    pub(super) async fn keys(&self, text: &str) -> E2eResult<()> {
        type_text(&self.term, text).await
    }

    pub(super) async fn key(&self, key: Key) -> E2eResult<()> {
        press(&self.term, key).await
    }

    /// Escape, then the pause a key behind an Escape needs.
    pub(super) async fn escape(&self) -> E2eResult<()> {
        press(&self.term, Key::Escape).await?;
        tokio::time::sleep(KEY_GAP).await;
        Ok(())
    }

    /// A `:` command, run.
    pub(super) async fn command(&self, text: &str) -> E2eResult<()> {
        type_text(&self.term, &format!(":{text}")).await?;
        press(&self.term, Key::Enter).await
    }

    /// A failed project save stays in the form. Success and cancelling
    /// the form both return to the picker. Both overlays leave the header
    /// visible behind them and consume any command sent there.
    pub(super) async fn to_main(&self) -> E2eResult<()> {
        for _ in 0..4 {
            let screen = self.screen().await;
            if screen.contains(MAIN_MARKER)
                && ![
                    " New Project ",
                    " Edit Project ",
                    " Workspaces ",
                    " Assign Project ",
                ]
                .iter()
                .any(|title| screen.contains(title))
            {
                return Ok(());
            }
            self.escape().await?;
        }
        Err(test_error(format!(
            "could not reach the main list:\n{}",
            self.screen().await
        )))
    }

    /// Escape can leave Issues for its project's list, but it cannot
    /// switch workspaces. Use the picker there to reach the global list.
    pub(super) async fn leave_project(&self, name: &str) -> E2eResult<()> {
        let header = format!("{name} / Sessions");
        for _ in 0..4 {
            let screen = self.screen().await;
            if screen.contains(MAIN_MARKER) {
                return self.to_main().await;
            }
            if screen.contains(&header) {
                self.keys(" p").await?;
                self.wait_for(" Workspaces ").await?;
                self.keys("all projects").await?;
                self.key(Key::Enter).await?;
                return visible(&self.term, MAIN_MARKER).await;
            }
            self.escape().await?;
        }
        Err(test_error(format!(
            "could not leave {name}:\n{}",
            self.screen().await
        )))
    }

    /// Wait until `text` is on the screen (a text only the wanted state shows).
    pub(super) async fn wait_for(&self, text: &str) -> E2eResult<String> {
        let deadline = tokio::time::Instant::now() + WINDOW;
        loop {
            let screen = self.screen().await;
            if screen.contains(text) {
                return Ok(screen);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(test_error(format!(
                    "expected {text:?} on the screen; screen:\n{screen}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Wait for the terminal to say how an action ended (see [`await_seen`]).
    pub(super) async fn await_seen(
        &self,
        success: &str,
        methods: &[&str],
        failures: &[&str],
    ) -> Result<Seen, Fault> {
        Ok(await_seen(&self.term, success, methods, failures, WINDOW).await?)
    }
}

/// How the terminal showed that an action ended.
#[derive(Debug)]
pub(super) enum Seen {
    /// The wanted text is on the screen.
    Success,
    /// The terminal's one line for an unserved method, naming it.
    Unserved(String, String),
    /// One of the terminal's failure lines, which is not an unserved one.
    Failure(String),
}

impl Seen {
    /// The step's result: a pass saying `detail`, an unserved method or a
    /// failure.
    pub(super) fn into_result(self, detail: &str) -> Result<String, Fault> {
        match self {
            Self::Success => Ok(detail.to_string()),
            Self::Unserved(method, line) => Err(Fault::Unserved(
                vec![method],
                format!("the terminal showed: {line}"),
            )),
            Self::Failure(line) => Err(Fault::Failed(format!("the terminal showed: {line}"))),
        }
    }
}

/// The first of the screen's unserved-method lines that names one of
/// `methods` (any method when `methods` is empty), with its text.
fn first_unserved(screen: &str, methods: &[&str]) -> Option<(String, String)> {
    let named = unserved_in_screen(screen)
        .into_iter()
        .find(|method| methods.is_empty() || methods.contains(&method.as_str()))?;
    let line = screen
        .lines()
        .find(|line| line.contains(UNSERVED_PREFIX))
        .unwrap_or_default()
        .trim()
        .to_string();
    Some((named, line))
}

/// The first screen line that holds one of the `failures` texts.
fn failure_line(screen: &str, failures: &[&str]) -> Option<String> {
    screen
        .lines()
        .find(|line| failures.iter().any(|failure| line.contains(failure)))
        .map(|line| line.trim().to_string())
}

/// Wait until the screen shows `success`, or the one line for an unserved
/// method in `methods` (a notice an earlier step left names another method
/// and is not read), or a line holding one of `failures`. None of the three
/// within `window` is an error that carries the screen. An unserved line is
/// looked for before a failure line, because the terminal wraps it in one
/// (`Reassign failed: This daemon does not support ...`).
pub(super) async fn await_seen(
    term: &Terminal,
    success: &str,
    methods: &[&str],
    failures: &[&str],
    window: Duration,
) -> E2eResult<Seen> {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let screen = term.screen().await.text();
        if screen.contains(success) {
            return Ok(Seen::Success);
        }
        if let Some((method, line)) = first_unserved(&screen, methods) {
            return Ok(Seen::Unserved(method, line));
        }
        if let Some(line) = failure_line(&screen, failures) {
            return Ok(Seen::Failure(line));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(test_error(format!(
                "expected {success:?}, an unserved line for {methods:?} or one of {failures:?} within {window:?}; screen:\n{screen}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---------------------------------------------------------------------------
// Reading the daemon through the harness client
// ---------------------------------------------------------------------------

/// Which of the daemon's lists a session is looked for in.
#[derive(Debug, Clone, Copy)]
pub(super) enum Place {
    Live,
    Archived,
    Trash,
}

pub(super) async fn find_session(
    client: &mut DaemonClient,
    id: uuid::Uuid,
    place: Place,
) -> Result<Option<Session>, Fault> {
    let sessions = match place {
        Place::Live => client.list_sessions().await?,
        Place::Archived => client.list_archived_sessions(None).await?,
        Place::Trash => client.list_deleted_sessions(None).await?,
    };
    Ok(sessions.into_iter().find(|session| session.id == id))
}

/// Wait until `holds` is true of the session as the daemon lists it in
/// `place` (`None` when it is not in that list); `what` says what is waited
/// for.
pub(super) async fn daemon_holds(
    client: &mut DaemonClient,
    id: uuid::Uuid,
    place: Place,
    what: &str,
    holds: impl Fn(Option<&Session>) -> bool,
) -> Result<String, Fault> {
    let deadline = tokio::time::Instant::now() + WINDOW;
    loop {
        let found = find_session(client, id, place).await?;
        if holds(found.as_ref()) {
            return Ok(format!("the daemon holds: {what}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Fault::failed(format!(
                "the daemon never held: {what}; its row: {:?}",
                found.map(|session| (session.status, session.title, session.pinned_at))
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Launch a session through the harness client, as the first-daemon cases do:
/// the stand-in provider answers and finishes. A prompt holding
/// `FAKE_CLAUDE_HOLD` keeps its turn open until [`Case::release_file`] exists.
pub(super) async fn launch(
    client: &mut DaemonClient,
    work: &Path,
    query: &str,
) -> Result<uuid::Uuid, Fault> {
    let params = serde_json::json!({
        "query": query,
        "working_dir": work,
        "provider": "Claude",
        "tags": ["untagged"],
    });
    Ok(client.launch_session_params_response(params).await?)
}

/// Wait until the session is Completed on the daemon.
pub(super) async fn wait_completed(
    client: &mut DaemonClient,
    id: uuid::Uuid,
) -> Result<String, Fault> {
    daemon_holds(
        client,
        id,
        Place::Live,
        "the session is Completed",
        |found| found.is_some_and(|session| session.status == SessionStatus::Completed),
    )
    .await
}

// ---------------------------------------------------------------------------
// The terminal's list
// ---------------------------------------------------------------------------

/// Whether the terminal's list has a row holding `text`.
pub(super) fn list_has_row(screen: &str, text: &str) -> bool {
    list_rows(screen).iter().any(|row| row.contains(text))
}

// ---------------------------------------------------------------------------
// The entry point
// ---------------------------------------------------------------------------

/// The preflight: the capabilities answer, and the family methods a
/// `served_methods` list does not name.
async fn preflight(case: &mut Case, family: &[&str]) {
    let capabilities = case.client.get_daemon_capabilities().await;
    let capabilities = match capabilities {
        Ok(capabilities) => capabilities,
        Err(error) => {
            case.steps
                .failed("preflight", format!("GetDaemonCapabilities: {error}"));
            return;
        }
    };
    case.capabilities = Some(capabilities);
    if !case.list_present() {
        case.steps.passed(
            "preflight",
            "GetDaemonCapabilities carries no served_methods: no list to check the family against; walking anyway",
        );
        return;
    }
    let missing: Vec<&str> = family
        .iter()
        .copied()
        .filter(|method| case.listed(method) != Some(true))
        .collect();
    if missing.is_empty() {
        case.steps
            .passed("preflight", "served_methods names every family method");
        return;
    }
    case.steps.passed(
        "preflight",
        format!(
            "served_methods does not name these family methods: {}",
            missing.join(", ")
        ),
    );
}

async fn prepare_and_walk(case: &mut Case, family: &[&str], walk: Walk) -> E2eResult<()> {
    answer_first_start_prompt(&case.term, &mut case.evidence).await?;
    set_fence_off_in_settings(&case.term, &mut case.client, &mut case.evidence).await?;
    preflight(case, family).await;
    walk(case).await?;
    let closed = close_terminal(&case.term)
        .await
        .map(|()| "the terminal closed on :q".to_string())
        .map_err(Fault::from);
    case.steps.record("close-terminal", closed);
    Ok(())
}

/// Start the first daemon and the terminal, prepare, walk, stop. Returns the
/// evidence either way; the recorder holds every step.
async fn run_inside(
    h: &mut E2eHarness,
    evidence: Evidence,
    family: &'static [&'static str],
    walk: Walk,
) -> (Evidence, E2eResult<Recorder>) {
    h.phase = "family-start";
    let daemon = match start_first_daemon(h) {
        Ok(daemon) => daemon,
        Err(error) => return (evidence, Err(error)),
    };
    h.phase = "family-serving";
    let client = match wait_until_serving(h).await {
        Ok(client) => client,
        Err(error) => return (evidence, Err(error)),
    };
    h.phase = "family-terminal";
    let term = match spawn_tui(h, &daemon).await {
        Ok(term) => term,
        Err(error) => return (evidence, Err(error)),
    };
    let mut case = Case {
        term,
        client,
        daemon,
        evidence,
        steps: Recorder::default(),
        socket: h.socket_path.clone(),
        terminal_home: h.home_dir.clone(),
        capabilities: None,
    };
    let walked = prepare_and_walk(&mut case, family, walk).await;
    if let Err(error) = walked {
        case.steps.failed("walk", error.to_string());
    }
    let contradictions: Vec<String> = case
        .steps
        .unserved_methods()
        .into_iter()
        .filter(|method| case.listed(method) == Some(true))
        .collect();
    for method in contradictions {
        case.steps.failed(
            "served-methods-consistency",
            format!("{method} is named in served_methods but the daemon answered it as not served"),
        );
    }
    // A turn the stand-in still holds is let go, so that no stand-in outlives
    // a failed case waiting for its file.
    let _ = fs::write(case.release_file(), "");
    h.final_screen_text = Some(case.term.screen().await.text());
    let _ = case.term.kill().await;
    case.client.disconnect();
    h.phase = "family-stop";
    let stopped = stop_first_daemon(h)
        .await
        .map(|()| "SIGTERM: the daemon exited cleanly and removed its socket".to_string())
        .map_err(Fault::from);
    case.steps.record("daemon-stop", stopped);
    (case.evidence, Ok(case.steps))
}

/// Run one family case: the gate, the first daemon, the terminal, the walk,
/// the report. Green only when every step passed; otherwise the error holds
/// the whole report and names the evidence directory.
pub(super) async fn run_family_case(
    name: &'static str,
    family: &'static [&'static str],
    walk: Walk,
) -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let mut h = E2eHarness::for_first_daemon()?;
    let evidence = Evidence::from_environment()?;
    let (mut evidence, outcome) = run_inside(&mut h, evidence, family, walk).await;
    h.shutdown_daemon();
    let steps = match outcome {
        Ok(steps) => steps,
        Err(error) => {
            let kept = evidence.keep_failure(&h, &error.to_string())?;
            return Err(test_error(format!(
                "family case {name} could not run: {error}; evidence: {}",
                kept.display()
            )));
        }
    };
    let report = steps.report(name);
    evidence.write("family-report.txt", &report)?;
    if steps.verdict() == Verdict::Green {
        return evidence.logs(&h);
    }
    let kept = evidence.keep_failure(&h, &report)?;
    Err(test_error(format!(
        "{report}\nfamily evidence: {}",
        kept.display()
    )))
}
