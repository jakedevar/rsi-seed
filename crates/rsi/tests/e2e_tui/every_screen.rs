//! #1380 step 6: every remaining screen, opened once against the seed's
//! daemon (#9520). The case starts the first daemon with the helpers of
//! `first_daemon.rs`, answers the first-start prompt, leaves one Failed row
//! on the daemon, opens each screen of the STEP 6 table in TERMINAL-LANE.md
//! that a key or a `:` command reaches and then each offered Settings tab, and
//! reads each one: no raw RPC error, no protocol word, no "This daemon does
//! not support ..." line other than the ones the table expects there, and
//! then real content, a refusal, a notice or an empty state. Hidden tabs
//! are checked against the strip and tab order. At the end the terminal
//! closes on `:q` and the daemon is stopped with SIGTERM.
//!
//! A screen that is wrong does not stop the walk. Every screen is kept as a
//! text file and gets one line in `index.txt` (with `SEED_E2E_EVIDENCE_DIR`
//! set); the case fails at the end and names all that are wrong.
//!
//! Gated like every other case (`RSI_E2E=1`). It first ran on the hub for
//! #9523, inside the mask (TERMINAL-LANE.md, "STEP 5c"). Its directories are
//! the first daemon's scratch root under /tmp, outside any repository, and
//! it launches nothing fenced: the one launch it makes is refused by the new
//! home's fence and leaves a Failed row.
//!
//! Rows driven (ids of the table): O01, O02, O04, O05, O06, O10, O11, O17
//! (telescope), O18, V03, V06, V07, V08, K06, K08, K09, K11, and every
//! Settings section T01-T42. Rows not driven: the manual, the
//! embedded terminal, the git panel and btop (they start another program);
//! the screens that need an entity the daemon cannot hold yet (to-dos, a
//! question, issues, scheduled jobs); the screens first_daemon.rs drives
//! (launch, the fence row, the transcript); the rows that act on a session
//! the six methods of hub commit 9ef84835 will serve (interrupt, pending
//! messages), whose expected line would stop being true.
use super::first_daemon::{
    Evidence, FirstDaemon, NOT_SERVED, answer_first_start_prompt, close_terminal, press,
    start_first_daemon, stop_first_daemon, type_text, visible, wait_until_serving,
};
use super::*;
use rsi::settings_registry::{SETTINGS, SettingsGroup, SettingsSection};

/// The query of the session the case leaves on the daemon.
const QUERY: &str = "every screen";
/// What the terminal shows at rest: the header of the list's main zone.
const MAIN_MARKER: &str = "All projects / Sessions";
/// The title of the Settings page, as first_daemon.rs reads it.
const SETTINGS_TITLE: &str = "≡ Settings  ›";
/// What the Settings page shows while a changed row waits to be applied.
const PENDING_CHANGE: &str = "w apply";
const DEADLINE: Duration = Duration::from_secs(30);
/// Time for a background call's answer to reach the screen before it is read.
const SETTLE: Duration = Duration::from_millis(600);
/// How long a screen is given to show that it is open.
const OPEN_WAIT: Duration = Duration::from_secs(8);
/// How long a screen is given to be gone after its closing key.
const CLOSE_WAIT: Duration = Duration::from_secs(3);
/// The pause after an Escape before the next key: a key sent right behind an
/// Escape is read as an Alt chord.
const KEY_GAP: Duration = Duration::from_millis(400);
/// Words of the wire that an operator must never read on a screen.
const RAW_MARKERS: [&str; 12] = [
    "RPC error",
    "JSON error",
    "Protocol error",
    "IO error",
    "Connection closed",
    "Not connected to daemon",
    "Daemon busy",
    "Method not found",
    "-32601",
    "-32602",
    "config_field_not_supported",
    "session_token_not_supported",
];
/// The start of the one line the terminal prints for an unserved method.
const UNSUPPORTED: &str = "This daemon does not support ";

enum Step {
    Text(&'static str),
    Enter,
    Escape,
}

/// What an opened screen must show, beyond being open.
#[derive(Clone, Copy)]
enum Shows {
    /// Real content: this text of the screen's own.
    Content(&'static str),
    /// An empty state in the terminal's own words: this text.
    Empty(&'static str),
    /// The one line for an unserved method: one of `expected`.
    Refusal,
    /// A refusal the terminal words itself, without the daemon's one line:
    /// this text.
    Notice(&'static str),
}

/// One screen of the table: how it is opened, what shows that it is open,
/// the unserved-method lines the table expects on it, what it
/// must show, how it is closed, and a text of it that must then be gone
/// (`None` for a notice, which no key closes).
struct Screen {
    id: &'static str,
    open: &'static [Step],
    marker: &'static str,
    expected: &'static [&'static str],
    shows: Shows,
    close: &'static [Step],
    leaves: Option<&'static str>,
}

const TERMINAL_COLS: u16 = 140;
const TERMINAL_ROWS: u16 = 40;
const NO_LINES: &[&str] = &[];
/// An overlay closes on Escape.
const ESCAPE: &[Step] = &[Step::Escape];
/// A notice has nothing to close.
const NOTHING: &[Step] = &[];
const ARCHIVE_ZONE: &str = "All projects / Archive";
const EMPTY_TRASH: &str = "Trash is empty";
const STOP_ALL: &str = "This daemon does not support update model control policy.";
const GOTO: &str = "Unknown session: no session id starts with abcdef12";

// Hidden keys and exact commands both stop at the availability check.
// Separate each pair with a different notice so a stale bar cannot pass.

/// The screens reached by a key or a `:` command from the main view, in the
/// table's order. For a command that only shows its answer as a notice, the
/// marker is the expected line itself.
const SCREENS: &[Screen] = &[
    Screen {
        id: "O02 context help",
        open: &[Step::Text("?")],
        marker: "Context Help",
        expected: NO_LINES,
        shows: Shows::Content("NAVIGATION"),
        close: ESCAPE,
        leaves: Some("Context Help"),
    },
    Screen {
        id: "O01 command palette",
        open: &[Step::Text(" ;")],
        marker: "Commands ·",
        expected: NO_LINES,
        shows: Shows::Content(":commands"),
        close: ESCAPE,
        leaves: Some("Commands ·"),
    },
    Screen {
        id: "O04 theme picker",
        open: &[Step::Text(" T")],
        marker: " Theme ",
        expected: NO_LINES,
        shows: Shows::Content("Gruvbox Warm"),
        close: ESCAPE,
        leaves: Some("Gruvbox Warm"),
    },
    Screen {
        id: "O05 sort picker",
        open: &[Step::Text(" s")],
        marker: "Sort sessions",
        expected: NO_LINES,
        shows: Shows::Content("Idle the longest at the top"),
        close: ESCAPE,
        leaves: Some("Sort sessions"),
    },
    Screen {
        id: "O06 project picker",
        open: &[Step::Text(" p")],
        marker: "Workspaces",
        expected: NO_LINES,
        shows: Shows::Content("all projects"),
        close: ESCAPE,
        leaves: Some("Workspaces"),
    },
    Screen {
        id: "O10 notification browser",
        open: &[Step::Text(" n")],
        marker: "Notifications",
        expected: NO_LINES,
        shows: Shows::Content("HISTORY"),
        close: ESCAPE,
        leaves: Some("Notifications"),
    },
    // The file finder needs a project, and this daemon holds none: the
    // terminal says so and opens nothing.
    Screen {
        id: "O17 telescope",
        open: &[Step::Text("  ")],
        marker: "No project selected",
        expected: NO_LINES,
        shows: Shows::Empty("telescope requires an active project"),
        close: NOTHING,
        leaves: None,
    },
    Screen {
        id: "O18 diagnostics",
        open: &[Step::Text(":diag"), Step::Enter],
        marker: "diagnostics",
        expected: NO_LINES,
        shows: Shows::Content("render time"),
        close: ESCAPE,
        leaves: Some("render time"),
    },
    // The archive is a zone of the list, left with `gs` (the main zone).
    Screen {
        id: "V03 archive zone",
        open: &[Step::Text("ga")],
        marker: ARCHIVE_ZONE,
        expected: NO_LINES,
        shows: Shows::Empty("No archived sessions"),
        close: &[Step::Text("gs")],
        leaves: Some(ARCHIVE_ZONE),
    },
    // LATER (V08): needs ListScheduledJobs.
    Screen {
        id: "V08 scheduled jobs",
        open: &[Step::Text(" K")],
        marker: NOT_SERVED,
        expected: NO_LINES,
        shows: Shows::Notice(NOT_SERVED),
        close: NOTHING,
        leaves: Some("Scheduled Jobs"),
    },
    Screen {
        id: "O11 trash browser",
        open: &[Step::Text(" gX")],
        marker: EMPTY_TRASH,
        expected: NO_LINES,
        shows: Shows::Empty(EMPTY_TRASH),
        close: NOTHING,
        leaves: None,
    },
    // LATER (V06): needs ListPromptFiles, GetPromptFile, PutPromptFile.
    Screen {
        id: "V06 prompt creator",
        open: &[Step::Text(" gP")],
        marker: NOT_SERVED,
        expected: NO_LINES,
        shows: Shows::Notice(NOT_SERVED),
        close: NOTHING,
        leaves: Some("No prompts yet"),
    },
    Screen {
        id: "V07 issues workspace",
        open: &[Step::Text(" i")],
        marker: "Issues unavailable",
        expected: NO_LINES,
        shows: Shows::Empty("NO PROJECT SELECTED"),
        close: ESCAPE,
        leaves: Some("Issues unavailable"),
    },
    Screen {
        id: "K09 emergency stop",
        open: &[Step::Text(":stopall"), Step::Enter],
        marker: STOP_ALL,
        expected: &[STOP_ALL],
        shows: Shows::Refusal,
        close: NOTHING,
        leaves: None,
    },
    // LATER (K08): needs GetExternalReportSyncStatus, SyncExternalReportsNow.
    Screen {
        id: "K08 external reports",
        open: &[Step::Text(":external-reports"), Step::Enter],
        marker: NOT_SERVED,
        expected: NO_LINES,
        shows: Shows::Notice(NOT_SERVED),
        close: NOTHING,
        leaves: None,
    },
    Screen {
        id: "K06 go to session",
        open: &[Step::Text(":goto abcdef12"), Step::Enter],
        marker: GOTO,
        expected: NO_LINES,
        shows: Shows::Notice(GOTO),
        close: NOTHING,
        leaves: None,
    },
    // LATER (K11): needs LaunchIntakeSession.
    Screen {
        id: "K11 operator intake",
        open: &[Step::Text(":intake a request"), Step::Enter],
        marker: NOT_SERVED,
        expected: NO_LINES,
        shows: Shows::Notice(NOT_SERVED),
        close: NOTHING,
        leaves: None,
    },
];

/// The independent expectation for this daemon. All five tabs require
/// reads absent from its advertised list. Check their absence even at
/// the end of a group, where Right alone would silently pass over them.
const HIDDEN_TABS: &[SettingsSection] = &[
    SettingsSection::ApiProviders,
    SettingsSection::ProviderKeys,
    SettingsSection::ClaudeHooks,
    SettingsSection::ClaudeSkills,
    SettingsSection::McpServers,
];

fn settings_shows(section: SettingsSection, first_row: &'static str) -> Shows {
    match section {
        SettingsSection::Budgets => Shows::Empty("No explicit budget policies"),
        SettingsSection::Usage => Shows::Content("LIFETIME USAGE"),
        _ => Shows::Content(first_row),
    }
}

async fn run_step(term: &Terminal, step: &Step) -> E2eResult<()> {
    match step {
        Step::Text(text) => type_text(term, text).await,
        Step::Enter => press(term, Key::Enter).await,
        Step::Escape => {
            press(term, Key::Escape).await?;
            tokio::time::sleep(KEY_GAP).await;
            Ok(())
        }
    }
}

/// Every "This daemon does not support ..." sentence on the screen. A sentence
/// that a line break cut short is returned as far as it is visible.
fn refusal_lines(screen: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in screen.lines() {
        let mut rest = line;
        while let Some(at) = rest.find(UNSUPPORTED) {
            let tail = &rest[at..];
            let end = tail.find('.').map_or(tail.len(), |dot| dot + 1);
            found.push(tail[..end].to_string());
            rest = &tail[end..];
        }
    }
    found
}

/// What one opened screen turned out to show: its class for the index and the
/// text that put it there, or what is wrong with it.
type Verdict = std::result::Result<(Class, String), String>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Content,
    OneLine,
    Empty,
    Notice,
}

/// Read one opened screen: no word of the wire; no unserved-method line the
/// table does not expect here; and then what `shows` says it must show.
/// The terminal's top line is its notice bar, and a notice stays there until
/// another replaces it, well after its screen is closed. So in the bar a line
/// may also be one an `earlier` screen expected; anywhere below it, only this
/// screen's own lines may stand.
fn judge(screen: &str, shows: Shows, expected: &[&str], earlier: &[&str]) -> Verdict {
    for marker in RAW_MARKERS {
        if screen.contains(marker) {
            return Err(format!("the screen shows {marker:?}"));
        }
    }
    let (bar, body) = screen.split_once('\n').unwrap_or((screen, ""));
    for line in refusal_lines(body) {
        if !expected.iter().any(|own| own.starts_with(line.as_str())) {
            return Err(format!(
                "it shows {line:?}, which the table does not expect here"
            ));
        }
    }
    for line in refusal_lines(bar) {
        let known = expected
            .iter()
            .chain(earlier)
            .any(|allowed| allowed.starts_with(line.as_str()));
        if !known {
            return Err(format!(
                "its notice bar shows {line:?}, which no screen so far expects"
            ));
        }
    }
    let seen = refusal_lines(screen);
    match shows {
        Shows::Content(text) if screen.contains(text) => Ok((Class::Content, text.to_string())),
        Shows::Content(text) => Err(format!("its content {text:?} is not on the screen")),
        Shows::Empty(text) if screen.contains(text) => Ok((Class::Empty, text.to_string())),
        Shows::Empty(text) => Err(format!("its empty state {text:?} is not on the screen")),
        Shows::Notice(text) if screen.contains(text) => Ok((Class::Notice, text.to_string())),
        Shows::Notice(text) => Err(format!("its notice {text:?} is not on the screen")),
        Shows::Refusal => {
            let own: Vec<&str> = expected
                .iter()
                .copied()
                .filter(|line| seen.iter().any(|shown| line.starts_with(shown.as_str())))
                .collect();
            if own.is_empty() {
                Err(format!(
                    "none of its expected lines {expected:?} is on the screen"
                ))
            } else {
                Ok((Class::OneLine, own.join(" | ")))
            }
        }
    }
}

/// The index a person reads afterwards: one line per screen and section.
#[derive(Default)]
struct Index {
    lines: Vec<String>,
    content: usize,
    one_line: usize,
    empty: usize,
    notice: usize,
    hidden: usize,
    wrong: Vec<String>,
}

impl Index {
    fn record(&mut self, file: &str, id: &str, verdict: Verdict) {
        let (class, detail) = match verdict {
            Ok((Class::Content, text)) => {
                self.content += 1;
                ("content", text)
            }
            Ok((Class::OneLine, text)) => {
                self.one_line += 1;
                ("one line", text)
            }
            Ok((Class::Notice, text)) => {
                self.notice += 1;
                ("own words", text)
            }
            Ok((Class::Empty, text)) => {
                self.empty += 1;
                ("empty", text)
            }
            Err(fault) => {
                self.wrong.push(id.to_string());
                ("WRONG", fault)
            }
        };
        let detail = detail.replace('\n', " ");
        self.lines
            .push(format!("{file:<40} {id:<34} {class:<9} {detail}"));
    }

    fn text(&self) -> String {
        let total = self.content + self.one_line + self.notice + self.empty;
        format!(
            "{}\n\n{total} screens and sections read: {} real content, {} the expected one line, {} a refusal in the terminal's own words, {} an empty state; {} tabs not offered; {} wrong\n",
            self.lines.join("\n"),
            self.content,
            self.one_line,
            self.notice,
            self.empty,
            self.hidden,
            self.wrong.len()
        )
    }
}

/// A file-name form of a screen's id.
fn slug(id: &str) -> String {
    let mut out = String::new();
    for c in id.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// Whether the main view is showing and `leaves` is gone from it.
async fn at_main(term: &Terminal, leaves: Option<&str>) -> bool {
    let text = term.screen().await.text();
    text.contains(MAIN_MARKER)
        && !text.contains(SETTINGS_TITLE)
        && leaves.is_none_or(|gone| !text.contains(gone))
}

/// Close a screen with its own key and wait for the main view. Answers
/// whether that was enough. When it was not, the keys that close the other
/// kinds of screen are tried, so that the screens after this one are still
/// read from the main view; the caller writes the screen down as wrong.
async fn back_to_main(term: &Terminal, close: &[Step], leaves: Option<&str>) -> E2eResult<bool> {
    for step in close {
        run_step(term, step).await?;
    }
    let deadline = tokio::time::Instant::now() + CLOSE_WAIT;
    while tokio::time::Instant::now() < deadline {
        if at_main(term, leaves).await {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for rescue in [
        Step::Escape,
        Step::Text("q"),
        Step::Escape,
        Step::Text("gs"),
    ] {
        if at_main(term, leaves).await {
            break;
        }
        run_step(term, &rescue).await?;
        tokio::time::sleep(KEY_GAP).await;
    }
    Ok(false)
}

/// Open one screen, keep it, judge it, return to the main view. `earlier`
/// are the expected lines of the screens before it, which may still stand in
/// the notice bar. A screen that is wrong does not stop the walk: it is written to
/// the index and the case fails at the end with all of them.
async fn open_and_record(
    term: &Terminal,
    screen: &Screen,
    earlier: &[&str],
    evidence: &mut Evidence,
    index: &mut Index,
) -> E2eResult<()> {
    for step in screen.open {
        run_step(term, step).await?;
    }
    let opened = term.expect(screen.marker).timeout(OPEN_WAIT).await.is_ok();
    tokio::time::sleep(SETTLE).await;
    let text = term.screen().await.text();
    let file = evidence.screen_text(&slug(screen.id), &text)?;
    let verdict = if opened {
        judge(&text, screen.shows, screen.expected, earlier)
    } else {
        Err(format!("{:?} did not appear", screen.marker))
    };
    index.record(&file, screen.id, verdict);
    if !back_to_main(term, screen.close, screen.leaves).await? {
        let text = term.screen().await.text();
        let file = evidence.screen_text(&format!("{}-not-closed", slug(screen.id)), &text)?;
        index.record(
            &file,
            screen.id,
            Err("its closing key did not bring the main view back".to_string()),
        );
    }
    Ok(())
}

/// The first row of a Settings section, as the page labels it.
fn first_row_label(section: SettingsSection) -> E2eResult<&'static str> {
    SETTINGS
        .iter()
        .find(|spec| spec.section == section)
        .map(|spec| spec.label)
        .ok_or_else(|| test_error(format!("{section:?} has no settings row")))
}

/// Read every visible tab, then Tab once more in groups with hidden
/// sections. It must wrap to the first visible tab, including when the
/// group has just one tab. Keep that screen as evidence for the index.
async fn walk_settings(
    term: &Terminal,
    earlier: &[&str],
    evidence: &mut Evidence,
    index: &mut Index,
) -> E2eResult<()> {
    press(term, Key::Char(' ')).await?;
    press(term, Key::Char(',')).await?;
    visible(term, SETTINGS_TITLE).await?;
    for (position, group) in SettingsGroup::ALL.iter().enumerate() {
        press(
            term,
            if position == 0 {
                Key::Char('l')
            } else {
                Key::Right
            },
        )
        .await?;
        let (hidden, tabs): (Vec<_>, Vec<_>) =
            group.sections().partition(|tab| HIDDEN_TABS.contains(tab));
        let mut strip = String::new();
        for (i, &section) in tabs.iter().enumerate() {
            if i > 0 {
                press(term, Key::Tab).await?;
            }
            let crumb = format!("›  {}", section.label());
            let label = first_row_label(section)?;
            let opened = term.expect(&crumb).timeout(OPEN_WAIT).await.is_ok();
            tokio::time::sleep(SETTLE).await;
            let text = term.screen().await.text();
            let id = format!("Settings {}", section.label());
            let file = evidence.screen_text(&slug(&id), &text)?;
            // Breadcrumb and tab strip, above any row descriptions.
            for line in text.lines().skip(1).take(3) {
                strip.push_str(line);
                strip.push('\n');
            }
            let verdict = if !opened || !text.contains(&crumb) {
                Err(format!("the page's breadcrumb never read {crumb:?}"))
            } else if text.contains(PENDING_CHANGE) {
                Err("the walk left a pending change on the page".to_string())
            } else {
                judge(&text, settings_shows(section, label), NO_LINES, earlier)
            };
            index.record(&file, &id, verdict);
        }
        if hidden.is_empty() {
            continue;
        }
        let first = tabs.first().ok_or_else(|| test_error("no visible tab"))?;
        let crumb = format!("›  {}", first.label());
        press(term, Key::Tab).await?;
        tokio::time::sleep(SETTLE).await;
        let text = term.screen().await.text();
        let file = evidence.screen_text(&slug(&format!("wrap-{}", group.label())), &text)?;
        for tab in hidden {
            let id = format!("Settings {}", tab.label());
            if strip.contains(tab.label()) {
                index.record(&file, &id, Err("hidden tab on the strip".to_string()));
            } else if !text.contains(&crumb) || text.contains(PENDING_CHANGE) {
                index.record(
                    &file,
                    &id,
                    Err(format!("Tab did not wrap cleanly to {crumb}")),
                );
            } else if let Err(error) =
                judge(&text, Shows::Content(first.label()), NO_LINES, earlier)
            {
                index.record(&file, &id, Err(error));
            } else {
                index.hidden += 1;
                index.lines.push(format!(
                    "{file:<40} {id:<34} not offered; Tab wraps to {}",
                    first.label()
                ));
            }
        }
    }
    if !back_to_main(term, &[Step::Text("q")], Some(SETTINGS_TITLE)).await? {
        return Err(test_error("the Settings page did not close on `q`"));
    }
    Ok(())
}

/// One launch, refused by the new home's fence: it leaves a Failed row, which
/// is the one session the screens above are shown with. Nothing runs fenced.
async fn leave_one_failed_row(client: &mut DaemonClient, daemon: &FirstDaemon) -> E2eResult<()> {
    let params = serde_json::json!({
        "query": QUERY,
        "working_dir": daemon.work,
        "provider": "Claude",
        "tags": ["untagged"],
    });
    let _refused = client.launch_session_params_response(params).await;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while tokio::time::Instant::now() < deadline {
        let listed = client
            .list_sessions()
            .await
            .map_err(|error| test_error(format!("list sessions: {error}")))?;
        if listed.iter().any(|session| session.query == QUERY) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(test_error(
        "the daemon never listed the session of the case",
    ))
}

/// The terminal starts from an empty environment: the test process's own
/// variables never reach it. `env -i` runs the terminal with exactly the
/// variables below; the builder's own `.env` calls repeat the two a case must
/// always give (its home and its socket) for the scan of the harness. Its
/// working directory is the session's, as in the first-daemon case, and the
/// session token is empty.
async fn spawn_cleared(h: &E2eHarness, daemon: &FirstDaemon) -> E2eResult<Terminal> {
    let home = h.path_string(&h.home_dir)?;
    let socket = h.path_string(&h.socket_path)?;
    let variables = [
        format!("HOME={home}"),
        format!(
            "{}={}",
            rsi_common::identity::ENV_HOME,
            h.path_string(&h.daemon_home)?
        ),
        format!("TMPDIR={home}"),
        format!("{}=1", rsi_common::identity::ENV_TEST_SEAM_BINARY),
        format!("{}={socket}", rsi_common::identity::ENV_DAEMON_SOCKET_PATH),
        format!("{}=", rsi_common::identity::ENV_SESSION_TOKEN),
        format!("PATH={}", daemon.path),
        "TERM=xterm-256color".to_string(),
        "COLORTERM=truecolor".to_string(),
        "LANG=C.UTF-8".to_string(),
        "TZ=UTC".to_string(),
    ];
    let mut args: Vec<&str> = vec!["-i"];
    args.extend(variables.iter().map(String::as_str));
    args.push(&h.rsi_bin);
    Terminal::builder()
        .size(TERMINAL_COLS, TERMINAL_ROWS)
        .working_dir(daemon.work.clone())
        .env("HOME", &home)
        .env(rsi_common::identity::ENV_DAEMON_SOCKET_PATH, &socket)
        .spawn("/usr/bin/env", &args)
        .await
        .map_err(|error| test_error(format!("failed to spawn the terminal: {error:?}")))
}

/// The first-start prompt is shown only to a daemon that holds no session, so
/// it is answered first; then the case leaves its one Failed row and waits
/// for the terminal's own list to show it.
async fn drive(
    term: &Terminal,
    client: &mut DaemonClient,
    daemon: &FirstDaemon,
    evidence: &mut Evidence,
    index: &mut Index,
) -> E2eResult<()> {
    answer_first_start_prompt(term, evidence).await?;
    leave_one_failed_row(client, daemon).await?;
    visible(term, QUERY).await?;
    let mut earlier: Vec<&'static str> = Vec::new();
    for screen in SCREENS {
        open_and_record(term, screen, &earlier, evidence, index).await?;
        earlier.extend_from_slice(screen.expected);
    }
    walk_settings(term, &earlier, evidence, index).await?;
    close_terminal(term).await
}

async fn run_case(h: &mut E2eHarness, evidence: &mut Evidence) -> E2eResult<()> {
    h.phase = "every-screen-start";
    let daemon = start_first_daemon(h)?;
    h.phase = "every-screen-serving";
    let mut client = wait_until_serving(h).await?;
    h.phase = "every-screen-terminal";
    let term = spawn_cleared(h, &daemon).await?;
    let mut index = Index::default();
    let outcome = drive(&term, &mut client, &daemon, evidence, &mut index).await;
    h.final_screen_text = Some(term.screen().await.text());
    let _ = term.kill().await;
    client.disconnect();
    // The index is written whatever happened: it is what a person reads.
    evidence.write("index.txt", &index.text())?;
    outcome?;
    if !index.wrong.is_empty() {
        return Err(test_error(format!(
            "{} of the opened screens are wrong (see index.txt): {}",
            index.wrong.len(),
            index.wrong.join(", ")
        )));
    }
    h.phase = "every-screen-stop";
    stop_first_daemon(h).await
}

#[tokio::test]
async fn test_e2e_every_remaining_screen_opens_once_without_errors() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let mut h = E2eHarness::for_first_daemon()?;
    let mut evidence = Evidence::from_environment()?;
    let outcome = run_case(&mut h, &mut evidence).await;
    h.shutdown_daemon();
    let Err(error) = outcome else {
        return evidence.logs(&h);
    };
    let kept = evidence.keep_failure(&h, &error.to_string())?;
    Err(test_error(format!(
        "{error}; every-screen evidence: {}",
        kept.display()
    )))
}
