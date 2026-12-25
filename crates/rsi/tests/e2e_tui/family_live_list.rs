//! #1380 STEP 8, family case C1: the live list (hub #9531).
//!
//! Methods: `Subscribe`, `ListSessionChildren`, and the `served_methods` field
//! of `GetDaemonCapabilities`. The case checks, from the terminal's side:
//!
//! - `served_methods` is present, names every method of the daemon's first
//!   working slice the terminal asks for (once a daemon sends a list, the
//!   terminal never sends a method the list does not name), and the LATER
//!   features (`DaemonFeature` in `served_methods.rs`) the list does not name
//!   are hidden: no key, no command, no Settings tab;
//! - the terminal is push-fed, not poll-fed. It leaves no marker on its
//!   screen: it is marked by the capabilities answer (`push_notifications`),
//!   by the line `push notification stream connected` in its own log, and by
//!   the absence of the poll-fed path, whose list refresh comes every 2 s
//!   (`session_list_is_poll_fed`, crates/rsi/src/app/hierarchy_effect.rs). A
//!   session the harness client launches therefore shows in the terminal's
//!   list within 1.5 s, below that tick, and a second stream opened with the
//!   terminal's own `NotificationStream` receives a push event for it;
//! - `ListSessionChildren` answers the root with the launched session and a
//!   leaf with zero children, with no refusal on the terminal's screen. The
//!   stand-in provider cannot spawn children, and `LaunchSession` refuses
//!   `parent_id` (the case cannot make a container), so a non-empty answer is
//!   not exercised.
//!
//! The reference is the old daemon at 54767c1d6148 (TERMINAL-LANE.md, "STEP
//! 8"). Gated like every other case (`RSI_E2E=1`); compiled and never run by
//! the terminal lane.
use super::family_support::{
    Case, Fault, MAIN_MARKER, Walk, launch, list_has_row, run_family_case, select_row,
    unserved_in_screen,
};
use super::first_daemon::{NOT_SERVED, press, terminal_log, visible};
use super::*;
use rsi::notification_stream::{NotificationStream, NotificationStreamEvent};
use rsi::served_methods::{DaemonFeature, HiddenFeatures};
use rsi::settings_registry::{SettingsGroup, SettingsSection};
use std::future::Future;
use std::pin::Pin;
use std::result::Result;

/// The methods of this family.
const FAMILY: &[&str] = &["Subscribe", "ListSessionChildren"];
/// The methods the first daemon serves at c777374fbda1 (its `handle` in
/// crates/seedd/src/server.rs, and `LaunchSession`/`ContinueSession`): a list
/// that omits one makes the terminal stop sending it.
const BASE_METHODS: &[&str] = &[
    "GetDaemonCapabilities",
    "GetDaemonInfo",
    "GetHealthStatus",
    "GetDaemonConfig",
    "UpdateDaemonConfig",
    "GetUsageStats",
    "GetModelControlStatus",
    "GetEfficiencyMetrics",
    "GetSandboxStorageStatus",
    "GetTargetPoolStatus",
    "ListSessions",
    "ListProjects",
    "ListLabels",
    "GetSession",
    "GetConversation",
    "GetConversationsSince",
    "LaunchSession",
    "ContinueSession",
];
/// The methods the terminal asks for in the rows the scoping table calls SLICE
/// (TERMINAL-LANE.md, "STEP 7 (worker 13)", section B) that other families own:
/// listed so that the report shows which of them a daemon's list does not name
/// yet. The case does not fail on them.
const SLICE_METHODS: &[&str] = &[
    "GetModelSegments",
    "OperatorTodoList",
    "OperatorTodoClose",
    "OperatorTodoReopen",
    "ListIssuesPage",
    "GetIssueBoard",
    "UpdateIssue",
    "DiscoverModels",
    "ListArchivedSessions",
    "QueueOperatorMessage",
    "ListOperatorMessages",
    "WithdrawOperatorMessage",
    "CreateProject",
    "UpdateProject",
    "DeleteProject",
    "UpdateSessionTitle",
    "GetSessionModelSwitchOptions",
    "QueueSessionModelUpdate",
    "AnswerQuestion",
    "UpdateModelControlPolicy",
    "CancelModelInvocation",
    "InterruptSessionNow",
    "InterruptSession",
    "TogglePin",
    "ArchiveSession",
    "UnarchiveSession",
    "DeleteSession",
    "MarkPendingArchive",
    "UpdateSessionProject",
    "ResolveSessionIdPrefix",
    "ListDeletedSessions",
    "UndeleteSession",
    "PurgeSession",
];
/// The field of the capabilities answer, named like a method for the report.
const SERVED_FIELD: &str = "GetDaemonCapabilities.served_methods";
/// The terminal's own log line when it opened the push stream.
const PUSH_LOG_LINE: &str = "push notification stream connected";
/// A row shows below the poll-fed tick (2 s) when the terminal is push-fed.
const PUSH_WINDOW: Duration = Duration::from_millis(1500);
/// How long the second stream is given to deliver an event.
const STREAM_WINDOW: Duration = Duration::from_secs(6);
/// Time for a key's effect to reach the screen before it is read.
const SETTLE: Duration = Duration::from_millis(1200);
const FIRST_QUERY: &str = "live row one";
const SECOND_QUERY: &str = "live row two";

#[derive(Default)]
struct State {
    first: Option<uuid::Uuid>,
}

/// How a screen is left after it opened.
#[derive(Clone, Copy)]
enum Close {
    Nothing,
    Quit,
}

/// A part of the terminal a daemon's list can hide: how it is reached, and what
/// shows that it is open.
struct Probe {
    id: &'static str,
    feature: DaemonFeature,
    /// Typed as given; a command is followed by Enter.
    keys: &'static str,
    command: bool,
    /// A text only the opened screen shows.
    opened: &'static str,
    close: Close,
}

const PROBES: &[Probe] = &[
    Probe {
        id: "V08-scheduled-jobs",
        feature: DaemonFeature::ScheduleBrowse,
        keys: " K",
        command: false,
        opened: "Scheduled Jobs",
        close: Close::Nothing,
    },
    Probe {
        id: "V06-prompt-creator",
        feature: DaemonFeature::PromptFiles,
        keys: " gP",
        command: false,
        opened: "No prompts yet",
        close: Close::Quit,
    },
    Probe {
        id: "K08-external-reports",
        feature: DaemonFeature::ExternalReports,
        keys: ":external-reports",
        command: true,
        opened: "",
        close: Close::Nothing,
    },
    Probe {
        id: "K11-intake",
        feature: DaemonFeature::Intake,
        keys: ":intake file a request",
        command: true,
        opened: "",
        close: Close::Nothing,
    },
    Probe {
        id: "K05-abandon-rotation",
        feature: DaemonFeature::AbandonRotation,
        keys: ":rotation-abandon",
        command: true,
        opened: "",
        close: Close::Nothing,
    },
];

/// The Settings tabs a list can hide, with the feature each needs.
const TABS: [(SettingsSection, DaemonFeature); 5] = [
    (
        SettingsSection::ApiProviders,
        DaemonFeature::CustomProvidersRead,
    ),
    (
        SettingsSection::ProviderKeys,
        DaemonFeature::ProviderKeysRead,
    ),
    (SettingsSection::ClaudeHooks, DaemonFeature::ClaudeHooksRead),
    (
        SettingsSection::ClaudeSkills,
        DaemonFeature::ClaudeSkillsRead,
    ),
    (SettingsSection::McpServers, DaemonFeature::McpServersRead),
];

fn unserved_field(detail: &str) -> Fault {
    Fault::Unserved(vec![SERVED_FIELD.to_string()], detail.to_string())
}

fn names(methods: &[&str]) -> Vec<String> {
    methods.iter().map(|method| (*method).to_string()).collect()
}

fn served_list_present(case: &Case) -> Result<String, Fault> {
    if !case.list_present() {
        return Err(unserved_field("the answer carries no served_methods"));
    }
    Ok("GetDaemonCapabilities carries served_methods".to_string())
}

/// The first daemon's own methods must all be named: the terminal does not
/// send what the list leaves out, so a gap here breaks what works today.
fn list_names_base(case: &Case) -> Result<String, Fault> {
    if !case.list_present() {
        return Err(unserved_field(
            "no list to check the first daemon's methods against",
        ));
    }
    let missing: Vec<&str> = BASE_METHODS
        .iter()
        .copied()
        .filter(|method| case.listed(method) != Some(true))
        .collect();
    if !missing.is_empty() {
        return Err(Fault::failed(format!(
            "served_methods leaves out methods the first daemon serves: {}",
            missing.join(", ")
        )));
    }
    Ok(format!("all {} base methods are named", BASE_METHODS.len()))
}

fn list_names_family(case: &Case) -> Result<String, Fault> {
    if !case.list_present() {
        return Err(unserved_field("no list to check the family against"));
    }
    let missing: Vec<&str> = FAMILY
        .iter()
        .copied()
        .filter(|method| case.listed(method) != Some(true))
        .collect();
    if !missing.is_empty() {
        return Err(Fault::Unserved(
            names(&missing),
            "the list does not name them".to_string(),
        ));
    }
    Ok("the list names Subscribe and ListSessionChildren".to_string())
}

/// Informational: the SLICE methods of other families the list does not name.
fn list_slice_gaps(case: &mut Case) {
    if !case.list_present() {
        return;
    }
    let gaps: Vec<&str> = SLICE_METHODS
        .iter()
        .copied()
        .filter(|method| case.listed(method) != Some(true))
        .collect();
    case.steps.note(format!(
        "served_methods does not yet name {} of {} methods of the SLICE rows (other families own them): {}",
        gaps.len(),
        SLICE_METHODS.len(),
        gaps.join(", ")
    ));
}

/// The palette checks availability before dispatching a typed command.
/// It shows the same notice as a hidden key. Wait for the previous notice
/// to expire so every probe has to produce its own.
async fn probe_feature(
    case: &mut Case,
    probe: &Probe,
    hidden: HiddenFeatures,
) -> Result<String, Fault> {
    case.to_main().await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while case.screen().await.contains(NOT_SERVED) {
        if tokio::time::Instant::now() >= deadline {
            return Err(Fault::failed(
                "previous hidden feature notice did not clear",
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    case.keys(probe.keys).await?;
    if probe.command {
        case.key(Key::Enter).await?;
    }
    tokio::time::sleep(SETTLE).await;
    let screen = case.shot(&format!("hidden-{}", probe.id)).await?;
    let refused = screen
        .lines()
        .next()
        .is_some_and(|bar| bar.contains(NOT_SERVED));
    let opened = !probe.opened.is_empty() && screen.contains(probe.opened);
    let methods = probe.feature.methods();
    let refusals: Vec<String> = unserved_in_screen(&screen)
        .into_iter()
        .filter(|method| methods.contains(&method.as_str()))
        .collect();
    let verdict = if hidden.hides(probe.feature) {
        if !refused || opened || !refusals.is_empty() || !screen.contains(MAIN_MARKER) {
            Err(Fault::failed(format!(
                "{} did not give just the hidden feature notice for {}",
                probe.id,
                methods.join(", ")
            )))
        } else {
            Ok(format!(
                "hidden: served_methods does not name {}",
                methods.join(", ")
            ))
        }
    } else if refused || (probe.command && screen.contains("Unknown command")) {
        Err(Fault::failed(format!(
            "{} is hidden although served_methods names {}",
            probe.id,
            methods.join(", ")
        )))
    } else {
        Ok(format!(
            "offered: served_methods names {}",
            methods.join(", ")
        ))
    };
    if opened && matches!(probe.close, Close::Quit) {
        case.key(Key::Char('q')).await?;
    }
    case.to_main().await?;
    verdict
}

/// The Settings tabs of the features a list does not name are not on the
/// page: every group of the rail is shown in turn and the text read.
async fn settings_tabs_hidden(case: &mut Case, hidden: HiddenFeatures) -> Result<String, Fault> {
    case.to_main().await?;
    case.keys(" ,").await?;
    visible(&case.term, "≡ Settings  ›").await?;
    case.key(Key::Char('l')).await?;
    let mut seen = String::new();
    for _ in 0..SettingsGroup::ALL.len() {
        tokio::time::sleep(Duration::from_millis(300)).await;
        seen.push_str(&case.screen().await);
        case.key(Key::Right).await?;
    }
    case.shot("hidden-settings-tabs").await?;
    press(&case.term, Key::Char('q')).await?;
    visible(&case.term, MAIN_MARKER).await?;
    let shown: Vec<&str> = TABS
        .iter()
        .filter(|(section, feature)| hidden.hides(*feature) && seen.contains(section.label()))
        .map(|(section, _)| section.label())
        .collect();
    if !shown.is_empty() {
        return Err(Fault::failed(format!(
            "Settings tabs are on the page although served_methods does not name their reads: {}",
            shown.join(", ")
        )));
    }
    let hidden_tabs = TABS
        .iter()
        .filter(|(_, feature)| hidden.hides(*feature))
        .count();
    Ok(format!(
        "{hidden_tabs} of {} later tabs are hidden and none is on the page",
        TABS.len()
    ))
}

/// Every LATER feature a list does not name is hidden. Without a list nothing
/// is hidden by design, so there is nothing to check: the case asks for the
/// list.
async fn later_features_hidden(case: &mut Case) {
    if !case.list_present() {
        case.steps.record(
            "later-features-hidden",
            Err(unserved_field("without a list the terminal hides nothing")),
        );
        return;
    }
    let hidden = HiddenFeatures::for_socket(&case.socket);
    for probe in PROBES {
        let result = probe_feature(case, probe, hidden).await;
        case.steps.record(&format!("hidden-{}", probe.id), result);
    }
    let result = settings_tabs_hidden(case, hidden).await;
    case.steps.record("hidden-settings-tabs", result);
}

fn push_advertised(case: &Case) -> Option<bool> {
    case.capabilities
        .as_ref()
        .map(|capabilities| capabilities.push_notifications)
}

/// What a daemon that does not advertise push leaves the terminal with.
fn poll_fed() -> Fault {
    Fault::Unserved(
        vec!["Subscribe".to_string()],
        "GetDaemonCapabilities says push_notifications=false: the terminal never subscribes and is fed by its 2 s poll".to_string(),
    )
}

/// The marker of a push-fed terminal: it opened the stream and its log says so.
async fn push_marker(case: &mut Case) -> Result<String, Fault> {
    match push_advertised(case) {
        None => return Err(Fault::failed("GetDaemonCapabilities did not answer")),
        Some(false) => return Err(poll_fed()),
        Some(true) => {}
    }
    let deadline = tokio::time::Instant::now() + WINDOW_LOG;
    loop {
        let log = match terminal_log(&case.terminal_home)? {
            Some(path) => fs::read_to_string(path).map_err(|e| Fault::failed(e.to_string()))?,
            None => String::new(),
        };
        if log.contains(PUSH_LOG_LINE) {
            if log.contains("notification stream subscribe failed") {
                return Err(Fault::failed(
                    "the terminal's log says the stream was opened and then that subscribing failed",
                ));
            }
            return Ok(format!("the terminal's log says: {PUSH_LOG_LINE}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Fault::failed(format!(
                "push_notifications is true but the terminal's log never says {PUSH_LOG_LINE:?}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// How long the log is waited for.
const WINDOW_LOG: Duration = Duration::from_secs(10);

/// A session launched through the harness client shows in the terminal's list
/// below the poll-fed tick.
async fn session_appears(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let id = launch(&mut case.client, &case.daemon.work, FIRST_QUERY).await?;
    state.first = Some(id);
    let started = Instant::now();
    loop {
        let screen = case.screen().await;
        if list_has_row(&screen, FIRST_QUERY) {
            let took = started.elapsed();
            case.shot("first-row").await?;
            if took <= PUSH_WINDOW {
                return Ok(format!("the row showed {took:?} after the launch returned"));
            }
            return match push_advertised(case) {
                Some(false) => Err(poll_fed()),
                _ => Err(Fault::failed(format!(
                    "the row showed {took:?} after the launch, later than a push and in step with the 2 s poll"
                ))),
            };
        }
        if started.elapsed() > WINDOW_LIST {
            case.shot("first-row-missing").await?;
            return Err(Fault::failed(format!(
                "the row for {FIRST_QUERY:?} never showed in the terminal's list"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How long the list is waited for.
const WINDOW_LIST: Duration = Duration::from_secs(15);

/// A second stream, opened with the terminal's own `NotificationStream`
/// (which sends `Subscribe`), receives an event for a launch. A refused
/// acknowledgement arrives as a typed stream loss before any event.
async fn stream_delivers(case: &mut Case) -> Result<String, Fault> {
    let mut stream = NotificationStream::for_test_daemon(&case.client);
    tokio::time::sleep(Duration::from_millis(500)).await;
    launch(&mut case.client, &case.daemon.work, SECOND_QUERY).await?;
    let deadline = tokio::time::Instant::now() + STREAM_WINDOW;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = match tokio::time::timeout(left, stream.recv()).await {
            Err(_) => {
                return match push_advertised(case) {
                    Some(false) => Err(poll_fed()),
                    _ => Err(Fault::failed(format!(
                        "no push event within {STREAM_WINDOW:?} of a launch"
                    ))),
                };
            }
            Ok(None) => return Err(Fault::failed("the stream closed without an event")),
            Ok(Some(event)) => event,
        };
        match event {
            NotificationStreamEvent::Lost(loss) => return Err(loss.into()),
            NotificationStreamEvent::Bus(bus)
                if bus.event_type == "session_created"
                    || bus.event_type == "session_status_changed" =>
            {
                return Ok(format!("a {} event arrived for the launch", bus.event_type));
            }
            NotificationStreamEvent::Bus(_) => {}
        }
    }
}

/// `ListSessionChildren` with no parent lists the top level, which holds the
/// launched session.
async fn children_of_root(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = state
        .first
        .ok_or_else(|| Fault::failed("no session was launched"))?;
    let roots = case.client.list_session_children(None).await?;
    if !roots.iter().any(|session| session.id == id) {
        return Err(Fault::failed(format!(
            "the top level lists {} session(s) and not the launched one",
            roots.len()
        )));
    }
    Ok(format!(
        "the top level lists {} session(s), the launched one among them",
        roots.len()
    ))
}

/// A leaf has no children: the answer is empty, not a refusal.
async fn children_of_leaf(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = state
        .first
        .ok_or_else(|| Fault::failed("no session was launched"))?;
    let children = case.client.list_session_children(Some(id)).await?;
    if !children.is_empty() {
        return Err(Fault::failed(format!(
            "a leaf session lists {} child(ren)",
            children.len()
        )));
    }
    Ok("zero children for a leaf session, no refusal (the stand-in cannot spawn children and LaunchSession refuses parent_id)".to_string())
}

/// The terminal's tree view with the launched session: opened and left, no
/// refusal on the screen.
async fn terminal_tree(case: &mut Case) -> Result<String, Fault> {
    case.to_main().await?;
    select_row(&case.term, FIRST_QUERY).await?;
    case.key(Key::Enter).await?;
    tokio::time::sleep(SETTLE).await;
    let opened = case.shot("tree-opened").await?;
    case.to_main().await?;
    let list = case.shot("tree-list").await?;
    for screen in [&opened, &list] {
        if unserved_in_screen(screen)
            .iter()
            .any(|method| method == "ListSessionChildren")
        {
            return Err(Fault::Unserved(
                vec!["ListSessionChildren".to_string()],
                "the terminal showed its one line for it".to_string(),
            ));
        }
        if screen.contains("RPC error") {
            return Err(Fault::failed("the screen shows a raw RPC error"));
        }
    }
    Ok("the tree view opened and closed with no refusal on screen".to_string())
}

async fn walk(case: &mut Case) -> E2eResult<()> {
    let result = served_list_present(case);
    case.steps.record("served-methods-present", result);
    let result = list_names_base(case);
    case.steps.record("served-methods-names-base", result);
    let result = list_names_family(case);
    case.steps.record("served-methods-names-family", result);
    list_slice_gaps(case);
    later_features_hidden(case).await;

    let mut state = State::default();
    let result = push_marker(case).await;
    case.steps.record("terminal-is-push-fed", result);
    let result = session_appears(case, &mut state).await;
    case.steps
        .record("session-appears-without-poll-tick", result);
    let result = stream_delivers(case).await;
    case.steps.record("subscribe-stream-delivers", result);
    let result = children_of_root(case, &state).await;
    case.steps.record("list-session-children-root", result);
    let result = children_of_leaf(case, &state).await;
    case.steps
        .record("list-session-children-leaf-empty", result);
    let result = terminal_tree(case).await;
    case.steps.record("terminal-tree-no-refusal", result);
    Ok(())
}

fn walk_boxed(case: &mut Case) -> Pin<Box<dyn Future<Output = E2eResult<()>> + '_>> {
    Box::pin(walk(case))
}

#[tokio::test]
async fn test_e2e_family_live_list() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let walk: Walk = walk_boxed;
    run_family_case("live-list", FAMILY, walk).await
}
