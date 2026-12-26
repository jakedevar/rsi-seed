//! The older end-to-end cases of the terminal against a real daemon, and the
//! harness every case of this target shares.
//!
//! Every case starts the seed's daemon through `first_daemon::start_first_daemon`
//! (the daemon tests' private namespace, a scratch root under /tmp) and the
//! terminal through `first_daemon::spawn_tui`. The older start, with a home
//! under /tmp and no namespace, is gone (TERMINAL-LANE.md, "LANE 3 group d"
//! lists the cases that moved and the cases that were retired).

use rsi::client::DaemonClient;
use rsi_common::issue_workspace::CreateIssueV2RequestV1;
use rsi_common::types::{SessionProvider, SessionStatus};
// #9617: PermissionsExt is only used inside Linux-only start_first_daemon.
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::HashSet,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use termwright::prelude::*;

#[path = "e2e_tui/editing_mode.rs"]
mod editing_mode;
#[path = "e2e_tui/every_screen.rs"]
mod every_screen;
#[path = "e2e_tui/family_issues.rs"]
mod family_issues;
#[path = "e2e_tui/family_live_list.rs"]
mod family_live_list;
#[path = "e2e_tui/family_models.rs"]
mod family_models;
#[path = "e2e_tui/family_projects.rs"]
mod family_projects;
#[path = "e2e_tui/family_session_edits.rs"]
mod family_session_edits;
#[path = "e2e_tui/family_support.rs"]
mod family_support;
#[path = "e2e_tui/first_daemon.rs"]
mod first_daemon;
#[path = "e2e_tui/issue_board.rs"]
mod issue_board;
#[path = "e2e_tui/issue_jump.rs"]
mod issue_jump;
#[path = "e2e_tui/terminal_close.rs"]
mod terminal_close;

type E2eResult<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Parse the selected row marker and the `n/total` focus counter off a frame.
fn parse_settings_frame(screen: &str) -> Option<(String, usize, usize)> {
    // Termwright exposes PTY chunks, which can contain a mixture of the old
    // and new views. Only read markers and counters belonging to Settings:
    // session rows also have a marker and their detail has a retry `0/0`.
    screen.lines().find(|line| line.contains("≡ Settings  ›"))?;
    let marker = screen.lines().find_map(|line| {
        line.find("│▌ ").map(|index| {
            line[index + '│'.len_utf8()..]
                .split("  ")
                .next()
                .expect("selected marker has a first column")
                .trim_end()
                .to_string()
        })
    })?;
    let (selected, total) = screen
        .lines()
        .filter(|line| line.contains('╭'))
        .flat_map(str::split_whitespace)
        .find_map(|token| {
            let (selected, total) = token.split_once('/')?;
            let selected = selected.parse::<usize>().ok()?;
            let total = total.parse::<usize>().ok()?;
            (selected > 0 && selected <= total).then_some((selected, total))
        })?;
    Some((marker, selected, total))
}

#[test]
fn test_settings_frame_reads_settings_focus_from_mixed_pty_output() {
    // Both views can coexist while a repaint is being read. The session's
    // marker, retry count and unrelated fraction must not drive Settings.
    let screen = "≡ Settings  ›  ⊡ Providers & Sandboxes  ›  Sandbox Storage
▌ E2E authenticated cache fixture
× failed   ↺ retry 0/0   • unread
╭─ CATEGORIES ─╮ ╭─ ⊡ PROVIDERS & SANDBOXES ─ 23/29 ─╮
│                 │ │▌ Preview cache reclaim  ·····  Preview  1/1 checked │";
    assert_eq!(
        parse_settings_frame(screen),
        Some(("▌ Preview cache reclaim".to_string(), 23, 29))
    );
}

#[test]
fn test_settings_frame_waits_for_settings_header_and_border_counter() {
    for screen in [
        "All projects / Sessions\n▌ E2E authenticated cache fixture\n↺ retry 0/0\n│ │▌ Preview cache reclaim  ·····  Preview │",
        "≡ Settings  ›  Sandbox Storage\n▌ E2E authenticated cache fixture\n↺ retry 0/0\n│ │▌ Preview cache reclaim  ·····  Preview │",
        "≡ Settings  ›  Sandbox Storage\n╭─ ⊡ PROVIDERS & SANDBOXES ─ 0/0 ─╮\n│ │▌ Preview cache reclaim  ·····  Preview │",
    ] {
        assert_eq!(
            parse_settings_frame(screen),
            None,
            "partial frame: {screen}"
        );
    }
}

/// Wait for Settings' own selected row and counter in the same snapshot.
/// After navigation, both must advance: either alone can be from a PTY chunk
/// partway through the repaint.
async fn settled_settings_frame(
    term: &Terminal,
    target: &str,
    step: usize,
    advanced_from: Option<(&str, usize)>,
) -> E2eResult<(String, String, usize, usize)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let screen = term.screen().await.text();
        if let Some((marker, selected, total)) = parse_settings_frame(&screen) {
            if advanced_from
                .is_none_or(|(previous, index)| marker != previous && selected == index + 1)
            {
                return Ok((screen, marker, selected, total));
            }
        }
        if Instant::now() >= deadline {
            return Err(test_error(format!(
                "settings target {target:?} did not reach a focused settings frame at step {step} after {advanced_from:?}; screen:\n{screen}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn select_settings_row(term: &Terminal, target: &str, max_steps: usize) -> E2eResult<()> {
    let mut observed = HashSet::new();
    let mut advanced_from = None;
    let target_marker = format!("▌ {target}");
    for step in 0..=max_steps {
        let (screen, marker, selected_index, total_items) = settled_settings_frame(
            term,
            target,
            step,
            advanced_from
                .as_ref()
                .map(|(marker, index): &(String, usize)| (marker.as_str(), *index)),
        )
        .await?;
        if marker == target_marker {
            return Ok(());
        }
        if !observed.insert(marker.clone()) {
            return Err(test_error(format!(
                "settings target {target:?} repeated selected row {marker:?} at step {step}; screen:\n{screen}"
            )));
        }
        if step == max_steps {
            return Err(test_error(format!(
                "settings target {target:?} exhausted {max_steps} steps; last selected {marker:?}; screen:\n{screen}"
            )));
        }
        if selected_index >= total_items {
            return Err(test_error(format!(
                "settings target {target:?} is unreachable below final row {selected_index}/{total_items}; screen:\n{screen}"
            )));
        }
        term.send_key(Key::Char('j'))
            .await
            .map_err(|error| test_error(format!("navigate to {target:?}: {error:?}")))?;
        advanced_from = Some((marker, selected_index));
    }
    unreachable!("bounded settings traversal always returns")
}

const PROJECT_NAME: &str = "E2E Project";
const ISSUE_TITLE: &str = "E2E issue workspace identity";
const TAG: &str = "e2e";

struct DaemonProcess {
    child: Child,
}

impl DaemonProcess {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct FixtureState {
    project_id: Option<uuid::Uuid>,
    issue_id: Option<uuid::Uuid>,
    issue_number: Option<i64>,
}

struct E2eHarness {
    _temp_dir: tempfile::TempDir,
    _sandbox_temp_dir: Option<tempfile::TempDir>,
    daemon_home: PathBuf,
    home_dir: PathBuf,
    socket_path: PathBuf,
    artifacts_dir: PathBuf,
    rsi_bin: String,
    // #9617: Read only inside Linux-only start_first_daemon.
    #[cfg(target_os = "linux")]
    rsid_bin_path: PathBuf,
    daemon: Option<DaemonProcess>,
    fixture: FixtureState,
    phase: &'static str,
    final_screen_text: Option<String>,
}

/// A daemon socket that accepts the transport but never answers proves the
/// first frame and input path do not depend on any startup RPC completing.
#[tokio::test]
async fn test_e2e_startup_readiness_withheld_rpc() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }

    let temp_dir = tempfile::Builder::new()
        .prefix("rsi-e2e-startup-held-")
        .tempdir_in("/tmp")?;
    let home_dir = temp_dir.path().join("home");
    let dot_rsi = home_dir.join(rsi_common::identity::HOME_DIR_NAME);
    fs::create_dir_all(&dot_rsi)?;
    let socket_path = dot_rsi.join(rsi_common::identity::SOCKET_FILENAME);
    let listener = tokio::net::UnixListener::bind(&socket_path)?;
    let held_server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let _held_stream = stream;
            std::future::pending::<()>().await;
        }
    });

    let rsi_bin = env!("CARGO_BIN_EXE_seed");
    let spawn_started = Instant::now();
    let term = Terminal::builder()
        .size(100, 36)
        .timeout(Duration::from_secs(5))
        .env("HOME", home_dir.to_string_lossy())
        .env(
            rsi_common::identity::ENV_DAEMON_SOCKET_PATH,
            socket_path.to_string_lossy(),
        )
        .env(rsi_common::identity::ENV_SESSION_TOKEN, "")
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        .env("TZ", "UTC")
        .spawn(rsi_bin, &[])
        .await
        .map_err(|error| test_error(format!("spawn withheld-RPC TUI: {error:?}")))?;

    let scenario = async {
        term.expect("Connecting to daemon")
            .timeout(Duration::from_secs(5))
            .await
            .map_err(|error| test_error(format!("positive bootstrap frame missing: {error:?}")))?;
        println!(
            "[startup-readiness] withheld first frame: {} ms",
            spawn_started.elapsed().as_millis()
        );

        let input_started = Instant::now();
        term.send_key(Key::Char('?'))
            .await
            .map_err(|error| test_error(format!("help while RPC held: {error:?}")))?;
        term.expect("Context Help — Session List")
            .timeout(Duration::from_secs(5))
            .await
            .map_err(|error| test_error(format!("help while RPC held missing: {error:?}")))?;
        println!(
            "[startup-readiness] withheld input response: {} ms",
            input_started.elapsed().as_millis()
        );
        term.send_key(Key::Char('?'))
            .await
            .map_err(|error| test_error(format!("close held-RPC help: {error:?}")))?;
        term.expect_gone("Context Help — Session List")
            .timeout(Duration::from_secs(5))
            .await
            .map_err(|error| test_error(format!("held-RPC help did not close: {error:?}")))?;

        term.send_key(Key::Char(' '))
            .await
            .map_err(|error| test_error(format!("blank-prompt leader: {error:?}")))?;
        term.send_key(Key::Char('N'))
            .await
            .map_err(|error| test_error(format!("open blank prompt: {error:?}")))?;
        term.type_str("startup draft stays here")
            .await
            .map_err(|error| test_error(format!("type held-RPC draft: {error:?}")))?;
        term.expect("startup draft stays here")
            .timeout(Duration::from_secs(5))
            .await
            .map_err(|error| test_error(format!("held-RPC draft missing: {error:?}")))?;
        term.send_key(Key::Ctrl('t'))
            .await
            .map_err(|error| test_error(format!("submit held-RPC draft: {error:?}")))?;
        term.expect("Daemon configuration is still loading")
            .timeout(Duration::from_secs(5))
            .await
            .map_err(|error| test_error(format!("config-pending refusal missing: {error:?}")))?;
        term.expect("startup draft stays here")
            .timeout(Duration::from_secs(5))
            .await
            .map_err(|error| test_error(format!("refused draft was not preserved: {error:?}")))?;

        term.resize(120, 40)
            .await
            .map_err(|error| test_error(format!("resize while RPC held: {error:?}")))?;
        term.expect("startup draft stays here")
            .timeout(Duration::from_secs(5))
            .await
            .map_err(|error| {
                test_error(format!("draft after held-RPC resize missing: {error:?}"))
            })?;

        // The refused draft is still open in the prompt overlay, which owns
        // every key: Ctrl-Q closes it, then the real `:q` command quits.
        term.send_key(Key::Ctrl('q'))
            .await
            .map_err(|error| test_error(format!("close held-RPC draft: {error:?}")))?;
        quit_tui(&term)
            .await
            .map_err(|error| test_error(format!("quit held-RPC TUI: {error:?}")))?;
        term.wait_exit()
            .await
            .map_err(|error| test_error(format!("held-RPC TUI did not quit cleanly: {error:?}")))?;
        Ok(())
    }
    .await;

    if scenario.is_err() {
        eprintln!(
            "[startup-readiness-held] final screen:\n{}",
            term.screen().await.text()
        );
    }
    let _ = term.kill().await;
    held_server.abort();
    scenario
}

impl E2eHarness {
    /// The harness of every case: the case starts its own daemon and its own
    /// stand-in provider (`first_daemon::start_first_daemon`). It makes
    /// nothing in the current directory and reads no PATH. Its home and
    /// artifacts directories are under /tmp.
    fn for_first_daemon() -> E2eResult<Self> {
        // Refuse before anything is created: no sibling daemon, no case.
        daemon_sibling()?;
        let temp_dir = tempfile::Builder::new()
            .prefix("rsi-e2e-tui-")
            .tempdir_in("/tmp")?;
        let temp_path = temp_dir.path().to_path_buf();
        let home_dir = temp_path.join("home");
        let daemon_home = home_dir.join("seed-home");
        fs::create_dir_all(&daemon_home)?;
        let artifacts_dir = temp_path.join("artifacts");
        fs::create_dir_all(&artifacts_dir)?;
        let rsi_bin = env!("CARGO_BIN_EXE_seed").to_string();
        require_prebuilt_siblings(&terminal_directory()?)?;
        Ok(Self {
            _temp_dir: temp_dir,
            home_dir,
            socket_path: daemon_home.join(rsi_common::identity::SOCKET_FILENAME),
            daemon_home,
            _sandbox_temp_dir: None,
            artifacts_dir,
            rsi_bin,
            // #9617: Field only exists on Linux where start_first_daemon runs.
            #[cfg(target_os = "linux")]
            rsid_bin_path: daemon_sibling()?,
            daemon: None,
            fixture: FixtureState::default(),
            phase: "setup",
            final_screen_text: None,
        })
    }

    /// A project registered at `repo` (a committed working tree, from
    /// `FirstDaemon::prepare_project`) and one open Issue in it, through the
    /// harness client. The seed daemon serves no `CreateContainer`, so the
    /// fixture holds no Group or Epic.
    async fn seed_fixture(&mut self, client: &mut DaemonClient, repo: &Path) -> E2eResult<()> {
        let project = client
            .create_project(
                PROJECT_NAME,
                Some(repo),
                Some("Issue workspace E2E fixture"),
                None,
            )
            .await
            .map_err(|error| test_error(format!("failed to seed project: {error}")))?;
        self.fixture.project_id = Some(project.id);

        let issue = client
            .create_issue_v2(CreateIssueV2RequestV1 {
                project_id: project.id,
                title: ISSUE_TITLE.to_string(),
                body: "Open, copy, cancel, and reopen this exact Issue".to_string(),
                priority: Some(2),
                labels: vec![TAG.to_string()],
                assignee: Some("operator".to_string()),
                idempotency_key: "e2e-issue-workspace-fixture-v1".to_string(),
            })
            .await
            .map_err(|error| test_error(format!("failed to seed Issue workspace row: {error}")))?
            .issue;
        self.fixture.issue_id = Some(issue.id);
        self.fixture.issue_number = Some(issue.display_number);

        Ok(())
    }

    fn shutdown_daemon(&mut self) {
        drop(self.daemon.take());
    }

    fn path_string(&self, path: &Path) -> E2eResult<String> {
        path.to_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| test_error(format!("path is not valid UTF-8: {}", path.display())))
    }
}

/// The directory of the terminal test binary: where the joint workspace puts
/// the daemon and the helper binaries.
fn terminal_directory() -> E2eResult<PathBuf> {
    Path::new(env!("CARGO_BIN_EXE_seed"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| test_error("rsi binary path has no parent"))
}

/// The daemon of a case: the sibling of the terminal test binary named by the
/// seed's identity, and nothing else. It is never looked up on PATH, with
/// `which` or in a home install. A case without that sibling fails here with
/// this message instead of passing.
fn daemon_sibling() -> E2eResult<PathBuf> {
    let daemon = terminal_directory()?.join(rsi_common::identity::DAEMON_BINARY);
    if daemon.is_file() {
        return Ok(daemon);
    }
    Err(test_error(format!(
        "e2e refused to run: the daemon {} is not beside the terminal test binary {}; build the daemon of this workspace first (scripts/e2e-prebuild-bins.txt); it is never looked up on PATH or in a home install",
        daemon.display(),
        env!("CARGO_BIN_EXE_seed")
    )))
}

/// #1757: the daemon looks its trusted siblings up next to itself. `cargo test
/// -p rsi` builds only `rsi`, so a missing sibling used to surface as an
/// unrelated assertion (a Codex launch failing with `provider_spawn_failed`).
/// Fail at harness setup instead, naming the single shared prebuild list.
fn require_prebuilt_siblings(bin_dir: &Path) -> E2eResult<()> {
    // #9627: include crate-local sibling list so exported and standalone terminal workspaces compile --all-targets cleanly.
    let missing: Vec<&str> = include_str!("fixtures/e2e-prebuild-bins.txt")
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            line.split_whitespace().nth(1)
        })
        .filter(|binary| !bin_dir.join(binary).is_file())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(test_error(format!(
        "e2e prebuild incomplete: {missing:?} not found in {}; build them first (list: crates/rsi/tests/fixtures/e2e-prebuild-bins.txt)",
        bin_dir.display()
    )))
}

/// Quit the TUI the way an operator does (#3434): Ctrl-C only shows a hint, so
/// Escape out of any overlay or insert state, then run the real `:q` command.
/// Every e2e test that ends its TUI goes through this one helper.
///
/// A view that owns every key and closes only on `q` is left
/// with a second attempt that presses `q` first. A TUI that still has not
/// exited afterwards is killed so a teardown never waits on it forever, and the
/// helper then reports failure: a terminal that ignored `:q` is not a pass.
async fn quit_tui(term: &Terminal) -> E2eResult<()> {
    let send = |key: Key| async move {
        term.send_key(key)
            .await
            .map(|_| ())
            .map_err(|error| test_error(format!("quit key: {error:?}")))
    };
    for close_overlay_first in [false, true] {
        if close_overlay_first {
            send(Key::Char('q')).await?;
        }
        send(Key::Escape).await?;
        send(Key::Escape).await?;
        for c in ":q".chars() {
            send(Key::Char(c)).await?;
        }
        send(Key::Enter).await?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if term.has_exited().await {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let killed = term.kill().await;
    Err(test_error(match killed {
        Ok(_) => "the terminal ignored :q and was killed".to_string(),
        Err(error) => format!("the terminal ignored :q and could not be killed: {error:?}"),
    }))
}

fn test_error(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
    std::io::Error::new(std::io::ErrorKind::Other, message.into()).into()
}
