//! #1380 step 5: the first end-to-end case against the seed's daemon (#9520).
//! It starts the daemon beside the terminal test binary on a scratch home and
//! shows the terminal an empty snapshot. A launch from the terminal is refused
//! because a new home stores worker_fs_isolation=enforce; the case reads the
//! refusal and the Failed row the daemon leaves. It sets the fence to off
//! through the terminal's own Settings row, launches again with a turn the
//! stand-in holds open, watches the terminal follow it in flight and settle,
//! continues the session from the terminal's composer and sees both turns,
//! then checks that a command absent from the advertised methods is hidden.
//! At the end the terminal closes on `:q`, the
//! daemon is stopped with SIGTERM and the case checks that it exited and took
//! its socket away.
//!
//! Gated like every other case (`RSI_E2E=1`). It first ran on the hub for
//! #9523, always inside a mount namespace that masks the old installation and
//! the operator's home (TERMINAL-LANE.md, "STEP 5c first run on the hub");
//! with `SEED_E2E_EVIDENCE_DIR` set it keeps the terminal's screens as text.
//! The daemon is started the way its own tests start it (`Instance::spawn` in
//! crates/seedd/tests/support/mod.rs).
use super::*;
use rsi_common::types::SandboxKind;

#[cfg(target_os = "linux")]
#[path = "../../../rsi-common/tests/support/isolate.rs"]
mod isolate;

const REFUSED_PROMPT: &str = "fenced launch";
const FIRST_PROMPT: &str = "first turn";
/// The first prompt as launched: the stand-in keeps a turn whose prompt holds
/// this word open until the file `release` appears beside it.
const HELD_PROMPT: &str = "first turn FAKE_CLAUDE_HOLD";
const SECOND_PROMPT: &str = "second turn";
/// What the terminal shows when the daemon refuses a launch with -32602: its
/// launch notice (`Launch failed: {error}; draft preserved`) around the
/// client's `RPC error ({code}): {message}`, whose message is the daemon's
/// `{code}: {detail}`. The detail is the daemon's own wording and is not
/// pinned here; the terminal drops `data.code`.
const LAUNCH_REFUSED_LINE: &str = "Launch failed: RPC error (-32602): worker_fs_isolation_";
/// The fence's two refusals of an enforced launch, as the daemon's own test
/// accepts them (crates/seedd/tests/turns.rs:149). Which one comes depends on
/// how the daemon was started: `unsupported` when the fence's canary runs and
/// the launch then has no scratch directory; `probe_failed` when the canary
/// itself cannot run (for example if the stand-in `systemd-run` cannot
/// execute the daemon through `/proc/<pid>/exe`).
const FENCE_REFUSALS: [&str; 2] = ["unsupported", "probe_failed"];
/// The session list's status glyphs for a Failed, a Completed and a Running
/// row: the navigator's own (`FAILED` and `DONE` in
/// crates/rsi-tui-base/src/ui/glyphs.rs; the table in the test at
/// crates/rsi/src/ui/session.rs:9165), not `status_icon`, which the detail
/// view uses.
const FAILED_ROW_GLYPH: &str = "\u{00D7}";
const COMPLETED_ROW_GLYPH: &str = "\u{2713}";
const RUNNING_ROW_GLYPH: &str = "\u{25CF}";
/// A word of the session list's column header; its rows are the lines below.
const LIST_HEADER: &str = "FUNCTION";
/// The mark the session list puts on its selected row.
const SELECTED_MARKER: char = '\u{258C}';
/// The Settings row of the fence, in the Worker Isolation tab.
const FENCE_ROW: &str = "Worker filesystem isolation";
/// What the stand-in provider says on every turn (`FAKE_CLAUDE` below).
const AGENT_LINE: &str = "PONG from the stand-in provider";
/// The palette and the key dispatcher share this notice for hidden actions.
pub(super) const NOT_SERVED: &str = "this daemon does not serve it";
const PROMPT_TITLE: &str = "Choose how you edit text";
const COLS: u16 = 140;
const ROWS: u16 = 40;
const DEADLINE: Duration = Duration::from_secs(30);
/// The session composer's mark while it has the keys (Standard editing mode).
const COMPOSER_FOCUSED: &str = "EDIT \u{203A}";
/// The pause after an Escape before the next key.
const KEY_GAP: Duration = Duration::from_millis(400);
/// Names a directory in which the case keeps what a person reads afterwards:
/// the terminal's screen as text at each step, the daemon's log, the
/// terminal's log. Unset, a passing case keeps nothing.
const EVIDENCE_DIR_VARIABLE: &str = "SEED_E2E_EVIDENCE_DIR";

/// The screens and logs of one run, written to the case's evidence directory.
pub(super) struct Evidence {
    dir: Option<PathBuf>,
    screens: usize,
}

impl Evidence {
    pub(super) fn from_environment() -> E2eResult<Self> {
        let dir = std::env::var_os(EVIDENCE_DIR_VARIABLE)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        if let Some(dir) = &dir {
            fs::create_dir_all(dir)?;
        }
        Ok(Self { dir, screens: 0 })
    }

    pub(super) fn write(&self, name: &str, text: &str) -> E2eResult<()> {
        if let Some(dir) = &self.dir {
            fs::write(dir.join(name), text)?;
        }
        Ok(())
    }

    /// Keep a screen text the caller already read, numbered in step order;
    /// returns the name of its file.
    pub(super) fn screen_text(&mut self, step: &str, text: &str) -> E2eResult<String> {
        self.screens += 1;
        let name = format!("{:02}-{step}.txt", self.screens);
        self.write(&name, text)?;
        Ok(name)
    }

    /// Keep the terminal's screen as plain text, numbered in step order.
    pub(super) async fn screen(&mut self, term: &Terminal, step: &str) -> E2eResult<()> {
        let text = term.screen().await.text();
        self.screen_text(step, &text).map(drop)
    }

    /// The daemon's log and the terminal's own log, as they stand.
    pub(super) fn logs(&self, h: &E2eHarness) -> E2eResult<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let daemon_log = h.artifacts_dir.join("rsid.log");
        if daemon_log.exists() {
            fs::copy(daemon_log, dir.join("seedd.log"))?;
        }
        if let Some(terminal_log) = terminal_log(&h.home_dir)? {
            fs::copy(terminal_log, dir.join("terminal.log"))?;
        }
        Ok(())
    }

    /// A failed case always keeps its evidence: in the named directory, or in
    /// a new one under /tmp that is left for the reader.
    pub(super) fn keep_failure(&mut self, h: &E2eHarness, error: &str) -> E2eResult<PathBuf> {
        let dir = match self.dir.clone() {
            Some(dir) => dir,
            None => tempfile::Builder::new()
                .prefix("rsi-e2e-first-failed-")
                .tempdir_in("/tmp")?
                .keep(),
        };
        self.dir = Some(dir.clone());
        let screen = h
            .final_screen_text
            .as_deref()
            .unwrap_or("the terminal did not start\n");
        self.write("failure.txt", &format!("phase: {}\n{error}\n", h.phase))?;
        self.write("screen-at-failure.txt", screen)?;
        self.logs(h)?;
        Ok(dir)
    }
}

/// A plain terminal logs under HOME. A test-seam terminal uses
/// TMPDIR/seed-test-home-<pid> even with SEED_HOME set. Both spawns give
/// it the same private directory for HOME and TMPDIR, so only this case's
/// terminal can leave a log here and teardown reclaims either home.
pub(super) fn terminal_log(home: &Path) -> E2eResult<Option<PathBuf>> {
    let mut found = None;
    for entry in fs::read_dir(home)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let test_home = name
            .strip_prefix("seed-test-home-")
            .is_some_and(|pid| pid.parse::<u32>().is_ok());
        if (test_home || name == "seed-home" || name == rsi_common::identity::HOME_DIR_NAME)
            && entry.file_type()?.is_dir()
        {
            let log = entry.path().join("tui.log");
            if log.is_file() && found.replace(log).is_some() {
                return Err(test_error("multiple terminal logs in the case home"));
            }
        }
    }
    Ok(found)
}

/// The stand-in `claude`, copied verbatim from `FAKE_CLAUDE` in
/// crates/seedd/tests/support/mod.rs at 774b160e705dcc788d6d1a0531e7d2148d983281
/// (#9520, the seed daemon's own stand-in provider): it records how it was
/// called, then prints one turn of the stream-json protocol, and with
/// `--resume <id>` it continues that native session.
#[cfg(target_os = "linux")]
const FAKE_CLAUDE: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
printf '%s\n' "$*" > "$dir/argv-$n.txt"
printf '%s' "$$" > "$dir/pid-$n.txt"
env | cut -d= -f1 | sort > "$dir/env-names-$n.txt"
printf '%s' "${SEED_HOME:-}" > "$dir/seed-home-$n.txt"
native="fake-native-1"
prev=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
case "$prompt" in *FAKE_CLAUDE_TRAP_INT*)
  trap '' INT;;
esac
case "$prompt" in *FAKE_CLAUDE_LOG_INT_STUBBORN*)
  trap "printf '%s' sigint > \"$dir/sigint-seen-$n.txt\"" INT;;
  *FAKE_CLAUDE_LOG_INT*)
  trap "printf '%s' sigint > \"$dir/sigint-seen-$n.txt\"; exit 0" INT;;
esac
case "$prompt" in *FAKE_CLAUDE_SCRIPT=*)
  script_name="${prompt#*FAKE_CLAUDE_SCRIPT=}"
  script_name="${script_name%% *}"
  printf '{"type":"system","subtype":"init","session_id":"%s","model":"us.anthropic.claude-opus-5-5-v1:0","claude_code_version":"0.0.0-fake"}\n' "$native"
  cat "$dir/$script_name"
  exit 0;;
esac
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-fake"}\n' "$native"
case "$prompt" in *FAKE_CLAUDE_TOOL_UNTRACKED_RESULT*)
  printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"running unnamed tool"},{"type":"tool_use","name":"Bash","input":{"command":"unnamed-build"}}]}}'
  printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_untracked","content":"unrelated result"}]}}'
  while [ ! -e "$dir/release_tool" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
  printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"unnamed build ok"}]}}'
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"unnamed tool done (call %s)"}]}}\n' "$n"
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":2,"total_cost_usd":0.0125,"result":"done","session_id":"%s"}\n' "$native"
  exit 0;;
esac
case "$prompt" in *FAKE_CLAUDE_TOOL_HOLD*)
  printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"running long tool"},{"type":"tool_use","id":"toolu_long","name":"Bash","input":{"command":"long-build"}}]}}'
  while [ ! -e "$dir/release_tool" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
  printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_long","content":"build ok"}]}}'
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"tool done (call %s)"}]}}\n' "$n"
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":2,"total_cost_usd":0.0125,"result":"done","session_id":"%s"}\n' "$native"
  exit 0;;
esac
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"considering"},{"type":"text","text":"PONG from the stand-in provider"},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"true"}}]}}'
printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}'
case "$prompt" in *FAKE_CLAUDE_TWO_STAGE*)
  while [ ! -e "$dir/release1" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
  printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"second stage (call %s)"}]}}\n' "$n"
  while [ ! -e "$dir/release2" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done;;
esac
case "$prompt" in *FAKE_CLAUDE_CHATTER*)
  while [ ! -e "$dir/release" ]; do
    [ -d "$dir" ] || exit 1
    printf '%s\n' '{"type":"content_block_delta","delta":{"type":"text_delta","text":"."}}'
    sleep 0.35
  done;;
esac
case "$prompt" in *FAKE_CLAUDE_HOLD*)
  while [ ! -e "$dir/release" ]; do [ -d "$dir" ] || exit 1; sleep 0.1; done;;
esac
safe_prompt=$(printf '%s' "$prompt" | tr '\r\n' '  ' | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"done (call %s): %s"}]}}\n' "$n" "$safe_prompt"
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":2,"total_cost_usd":0.0125,"result":"done","session_id":"%s"}\n' "$native"
"#;

/// The harness holds the scratch through log collection.
pub(super) struct FirstDaemon {
    /// The working directory of the launched session.
    pub(super) work: PathBuf,
    /// The PATH of the daemon and of the terminal: the stand-in's directory,
    /// then the system directories, nothing of the operator's.
    pub(super) path: String,
    /// The file whose appearance lets the stand-in finish a held turn.
    pub(super) release: PathBuf,
}

impl FirstDaemon {
    /// Project registration requires a committed tree. Keep the family
    /// cases whose launches expect a refusal outside Git.
    pub(super) fn prepare_project(&self) -> E2eResult<PathBuf> {
        // The independent session for the to-do panel has no project.
        // Keep its working directory outside the registered repository.
        self.prepare_repository("project", "family project\n")
    }

    fn prepare_repository(&self, name: &str, marker: &str) -> E2eResult<PathBuf> {
        let repo = self.work.join(name);
        fs::create_dir(&repo)?;
        fs::write(repo.join("fixture.txt"), marker)?;
        for args in [
            &["init", "-q", "--template=", "--initial-branch=main"][..],
            &["add", "--", "fixture.txt"],
            &["commit", "-q", "-m", "Project fixture"],
        ] {
            let output = Command::new("git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(&repo)
                .args([
                    "-c",
                    "user.name=Seed E2E",
                    "-c",
                    "user.email=seed@example.invalid",
                ])
                .args(args)
                .stdin(Stdio::null())
                .output()?;
            if !output.status.success() {
                return Err(test_error(format!(
                    "project fixture git {args:?}: {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
        }
        Ok(repo)
    }
}

/// A scratch directory outside any old harness home, as the daemon's own
/// tests pick it: a job's temporary directory can sit inside an old harness
/// sandbox, where the seed refuses to make its home. Short, so the socket
/// path fits.
#[cfg(target_os = "linux")]
fn scratch_root() -> E2eResult<tempfile::TempDir> {
    ["/tmp", "/var/tmp", "/dev/shm"]
        .iter()
        .find_map(|base| {
            tempfile::Builder::new()
                .prefix("rsi-e2e-first-")
                .tempdir_in(base)
                .ok()
        })
        .ok_or_else(|| test_error("no scratch directory under /tmp, /var/tmp or /dev/shm"))
}

/// Use the same private namespace as the daemon's own tests. The helper
/// sets HOME and the working directory after the environment is cleared.
#[cfg(target_os = "linux")]
pub(super) fn start_first_daemon(h: &mut E2eHarness) -> E2eResult<FirstDaemon> {
    let scratch = scratch_root()?;
    let root = scratch.path().canonicalize()?;
    let (work, bin, home) = (root.join("work"), root.join("bin"), root.join("seed-home"));
    for dir in [&work, &bin] {
        fs::create_dir_all(dir)?;
    }
    let stand_in = bin.join("claude");
    fs::write(&stand_in, FAKE_CLAUDE)?;
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755))?;
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let log = fs::File::create(h.artifacts_dir.join("rsid.log"))?;
    let daemon = h.rsid_bin_path.clone();
    let mut command = Command::new(daemon);
    command
        .env_clear()
        .env("PATH", &path)
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .arg("--home")
        .arg(&home)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    let isolated = isolate::isolate(&mut command, &root, true)?;
    assert_eq!(isolated.root, root);
    assert_eq!(isolated.user_home, root.join("home"));
    let child = command
        .spawn()
        .map_err(|error| test_error(format!("failed to spawn the daemon: {error}")))?;
    h.daemon = Some(DaemonProcess { child });
    h.socket_path = home.join(rsi_common::identity::SOCKET_FILENAME);
    h._sandbox_temp_dir = Some(scratch);
    h.home_dir = root;
    h.daemon_home = home;
    Ok(FirstDaemon {
        work,
        path,
        release: bin.join("release"),
    })
}

#[cfg(not(target_os = "linux"))]
pub(super) fn start_first_daemon(_: &mut E2eHarness) -> E2eResult<FirstDaemon> {
    Err(test_error("the daemon's private namespace requires Linux"))
}

/// Stop the daemon the way an operator or a service manager does, with
/// SIGTERM, and check that it exited cleanly and removed its socket.
pub(super) async fn stop_first_daemon(h: &mut E2eHarness) -> E2eResult<()> {
    let mut process = h
        .daemon
        .take()
        .ok_or_else(|| test_error("the daemon is not running"))?;
    let pid = nix::unistd::Pid::from_raw(i32::try_from(process.child.id())?);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM)
        .map_err(|error| test_error(format!("SIGTERM to the daemon: {error}")))?;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let status = loop {
        if let Some(status) = process.try_wait()? {
            break status;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(test_error(format!(
                "the daemon did not stop within {DEADLINE:?} of SIGTERM"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    if !status.success() {
        return Err(test_error(format!(
            "the daemon did not stop cleanly: {status}"
        )));
    }
    if h.socket_path.exists() {
        return Err(test_error("the daemon left its socket behind"));
    }
    Ok(())
}

pub(super) async fn press(term: &Terminal, key: Key) -> E2eResult<()> {
    term.send_key(key)
        .await
        .map(|_| ())
        .map_err(|error| test_error(format!("first daemon key: {error:?}")))
}

pub(super) async fn visible(term: &Terminal, text: &str) -> E2eResult<()> {
    let Err(error) = term.expect(text).timeout(DEADLINE).await else {
        return Ok(());
    };
    let screen = term.screen().await.text();
    Err(test_error(format!(
        "expected {text:?}: {error:?}; screen:\n{screen}"
    )))
}

pub(super) async fn type_text(term: &Terminal, text: &str) -> E2eResult<()> {
    for ch in text.chars() {
        press(term, Key::Char(ch)).await?;
    }
    Ok(())
}

/// Connect and ask for the session list until the daemon answers both,
/// failing early if the daemon exits first. Its start-up (the private
/// namespace included) is given 60 s, as its own tests give it.
pub(super) async fn wait_until_serving(h: &mut E2eHarness) -> E2eResult<DaemonClient> {
    let mut client = DaemonClient::for_test_daemon(&h.daemon_home);
    for _ in 0..600 {
        let exited = h
            .daemon
            .as_mut()
            .map(DaemonProcess::try_wait)
            .transpose()?
            .flatten();
        if let Some(status) = exited {
            return Err(test_error(format!(
                "the daemon exited before it served a session list: {status}"
            )));
        }
        let connected = client.connect().await.is_ok();
        let serving = connected && client.list_sessions().await.is_ok();
        if serving {
            return Ok(client);
        }
        client.disconnect();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(test_error("the daemon did not serve a session list in 60s"))
}

async fn session_status(
    client: &mut DaemonClient,
    session: uuid::Uuid,
) -> E2eResult<Option<SessionStatus>> {
    let sessions = client
        .list_sessions()
        .await
        .map_err(|error| test_error(format!("list sessions: {error}")))?;
    Ok(sessions
        .into_iter()
        .find(|candidate| candidate.id == session)
        .map(|candidate| candidate.status))
}

/// Wait until the stand-in has answered `turns` times and the session is
/// settled. A failed session is an error, not a wait.
async fn wait_turns(client: &mut DaemonClient, session: uuid::Uuid, turns: usize) -> E2eResult<()> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while tokio::time::Instant::now() < deadline {
        let answers = client
            .get_conversation(session, None)
            .await
            .map_err(|error| test_error(format!("GetConversation: {error}")))?
            .iter()
            .filter(|event| event.content.contains(AGENT_LINE))
            .count();
        let status = session_status(client, session).await?;
        if status == Some(SessionStatus::Failed) {
            return Err(test_error("the session failed instead of settling"));
        }
        if answers >= turns && status == Some(SessionStatus::Completed) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(test_error(format!(
        "the session did not settle with {turns} answered turn(s) in {DEADLINE:?}"
    )))
}

/// The terminal starts in a private directory. In All projects, launches
/// carry the terminal's own directory as `working_dir`, and the daemon refuses
/// a directory inside the old harness's home (#9517, `working_dir_required`
/// without one), where a test run from a sandbox would otherwise sit.
///
/// It starts from an empty environment. termwright's builder adds variables
/// to the test process's own and cannot clear them, so the terminal is run
/// through `env -i` with exactly the variables below; the builder's `.env`
/// calls repeat the three the harness scan looks for.
pub(super) async fn spawn_tui(h: &E2eHarness, daemon: &FirstDaemon) -> E2eResult<Terminal> {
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
        .size(COLS, ROWS)
        .working_dir(daemon.work.clone())
        .env("HOME", &home)
        .env(rsi_common::identity::ENV_DAEMON_SOCKET_PATH, &socket)
        .env("PATH", &daemon.path)
        .spawn("/usr/bin/env", &args)
        .await
        .map_err(|error| test_error(format!("failed to spawn the terminal: {error:?}")))
}

/// A fresh daemon stores no editing mode, so the terminal's first screen is
/// its first-start prompt, which owns every key until it is answered. The
/// case keeps that screen, answers with `s` (Standard) and waits until the
/// prompt is gone.
pub(super) async fn answer_first_start_prompt(
    term: &Terminal,
    evidence: &mut Evidence,
) -> E2eResult<()> {
    visible(term, PROMPT_TITLE).await?;
    evidence.screen(term, "first-start-prompt").await?;
    press(term, Key::Char('s')).await?;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while tokio::time::Instant::now() < deadline {
        if !term.screen().await.text().contains(PROMPT_TITLE) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(test_error("the first-start prompt did not close on `s`"))
}

/// The session list's rows: the lines below the list's column header.
pub(super) fn list_rows(screen: &str) -> Vec<&str> {
    screen
        .lines()
        .skip_while(|line| !line.contains(LIST_HEADER))
        .skip(1)
        .collect()
}

/// Whether `row` is the list row titled `text` with `glyph` in its status
/// column: the glyph is the last mark left of the title, apart from the
/// attention column's `!` or unread dot. With a detail open beside the list
/// the same screen line also carries transcript text, and the section
/// headings carry glyphs of their own; neither is matched by this.
fn row_has_status(row: &str, text: &str, glyph: &str) -> bool {
    let Some(at) = row.find(text) else {
        return false;
    };
    let left = row[..at].trim_end();
    let left = left
        .strip_suffix('!')
        .or_else(|| left.strip_suffix('\u{2022}'))
        .unwrap_or(left)
        .trim_end();
    left.ends_with(glyph)
}

/// Wait until the terminal's own session list has a row for `text` whose
/// status column shows `glyph`. The row is read below the list's column
/// header, so a notice or a restored draft that repeats the text is not it.
async fn row_shows(term: &Terminal, text: &str, glyph: &str) -> E2eResult<()> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let screen = term.screen().await.text();
        if list_rows(&screen)
            .iter()
            .any(|row| row_has_status(row, text, glyph))
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(test_error(format!(
                "the session list has no row for {text:?} showing {glyph:?}; screen:\n{screen}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Move the list's selection to the row for `text` with `j`/`k`, open it
/// with one `Enter` and wait for `marker` in its transcript. A second `Enter`
/// inside an open detail would focus the composer, so it is sent once.
async fn open_row(term: &Terminal, text: &str, marker: &str) -> E2eResult<()> {
    select_row(term, text).await?;
    press(term, Key::Enter).await?;
    visible(term, marker).await
}

/// Move the list's selection to the row holding `text` with `j`/`k`.
pub(super) async fn select_row(term: &Terminal, text: &str) -> E2eResult<()> {
    for _ in 0..40 {
        let screen = term.screen().await.text();
        let rows = list_rows(&screen);
        let target = rows.iter().position(|row| row.contains(text));
        let selected = rows.iter().position(|row| row.contains(SELECTED_MARKER));
        match (target, selected) {
            (Some(target), Some(selected)) if target == selected => return Ok(()),
            (Some(target), Some(selected)) if target < selected => {
                press(term, Key::Char('k')).await?;
            }
            _ => press(term, Key::Char('j')).await?,
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let screen = term.screen().await.text();
    Err(test_error(format!(
        "the list's selection never reached the row for {text:?}; screen:\n{screen}"
    )))
}

/// Wait for the terminal's notice of the refused launch: its launch line
/// around the client's error, naming one of the fence's two refusal codes.
async fn refusal_shown(term: &Terminal) -> E2eResult<()> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let screen = term.screen().await.text();
        if FENCE_REFUSALS
            .iter()
            .any(|code| screen.contains(&format!("{LAUNCH_REFUSED_LINE}{code}")))
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(test_error(format!(
                "expected {LAUNCH_REFUSED_LINE:?} and one of {FENCE_REFUSALS:?}; screen:\n{screen}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// Launch from the terminal the way an operator does: the `:blank <text>`
/// command, which sends the terminal's own `LaunchSession`.
async fn launch_from_terminal(term: &Terminal, prompt: &str) -> E2eResult<()> {
    type_text(term, &format!(":blank {prompt}")).await?;
    press(term, Key::Enter).await
}

/// The daemon's row for the session launched with `query`, once it is there:
/// its id, status and stop reason.
async fn wait_for_session(
    client: &mut DaemonClient,
    query: &str,
) -> E2eResult<(uuid::Uuid, SessionStatus, Option<String>)> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while tokio::time::Instant::now() < deadline {
        let sessions = client
            .list_sessions()
            .await
            .map_err(|error| test_error(format!("list sessions: {error}")))?;
        let found = sessions
            .into_iter()
            .find(|candidate| candidate.query == query)
            .map(|candidate| (candidate.id, candidate.status, candidate.stop_reason));
        if let Some(row) = found {
            return Ok(row);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(test_error(format!(
        "the daemon never listed a session launched with {query:?}"
    )))
}

/// Reach one Settings tab and focus its rows. The rail lists groups and each
/// group carries section tabs (`j` moves groups, `]` moves tabs); both orders
/// come from the registry. A reopen remembers the last tab.
async fn focus_settings_section(
    term: &Terminal,
    section: rsi::settings_registry::SettingsSection,
    row: &str,
) -> E2eResult<()> {
    use rsi::settings_registry::SettingsGroup;
    let group = section.group();
    let group_index = SettingsGroup::ALL
        .iter()
        .position(|candidate| *candidate == group)
        .ok_or_else(|| test_error("the settings group is missing from the registry"))?;
    let tab_index = rsi::settings_registry::SettingsSection::ALL
        .iter()
        .filter(|candidate| candidate.group() == group)
        .position(|candidate| *candidate == section)
        .ok_or_else(|| test_error("the settings tab is missing from its group"))?;
    for _ in 0..group_index {
        press(term, Key::Char('j')).await?;
    }
    for _ in 0..tab_index {
        press(term, Key::Char(']')).await?;
    }
    press(term, Key::Char('h')).await?;
    press(term, Key::Char('l')).await?;
    visible(term, row).await
}

/// Set worker_fs_isolation to `off` through the terminal's own Settings row:
/// the row is a cycle row of the Worker Isolation tab (`off`, `probe`,
/// `enforce`), `+` on the last value wraps to the first and stages it, `w`
/// applies it. The daemon's answer is read back over the harness's client.
pub(super) async fn set_fence_off_in_settings(
    term: &Terminal,
    client: &mut DaemonClient,
    evidence: &mut Evidence,
) -> E2eResult<()> {
    press(term, Key::Char(' ')).await?;
    press(term, Key::Char(',')).await?;
    visible(term, "≡ Settings  ›").await?;
    focus_settings_section(
        term,
        rsi::settings_registry::SettingsSection::WorkerIsolation,
        FENCE_ROW,
    )
    .await?;
    select_settings_row(term, FENCE_ROW, 64).await?;
    evidence.screen(term, "settings-fence-row").await?;
    press(term, Key::Char('+')).await?;
    press(term, Key::Char('w')).await?;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while tokio::time::Instant::now() < deadline {
        let config = client
            .get_daemon_config()
            .await
            .map_err(|error| test_error(format!("GetDaemonConfig: {error}")))?;
        if config["worker_fs_isolation"] == "off" {
            evidence.screen(term, "settings-fence-off").await?;
            press(term, Key::Char('q')).await?;
            return visible(term, "All projects / Sessions").await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let screen = term.screen().await.text();
    Err(test_error(format!(
        "the Settings row did not set worker_fs_isolation to off; screen:\n{screen}"
    )))
}

/// Wait until the open transcript shows both turns: the stand-in's line
/// twice, the second prompt as the operator's own message, and the line the
/// stand-in wrote back around each prompt it was given (so the second one
/// reached the provider, through the provider's own resumed session).
async fn both_turns_shown(term: &Terminal) -> E2eResult<()> {
    let first_echo = format!("done (call 1): {FIRST_PROMPT}");
    let second_echo = format!("done (call 2): {SECOND_PROMPT}");
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let screen = term.screen().await.text();
        if screen.matches(AGENT_LINE).count() >= 2
            && screen.contains(&first_echo)
            && screen.contains(&second_echo)
            && screen.matches(SECOND_PROMPT).count() >= 2
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(test_error(format!(
                "both turns should be on screen; screen:\n{screen}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// How many times the stand-in has answered in the daemon's stored transcript.
async fn answered_turns(client: &mut DaemonClient, session: uuid::Uuid) -> E2eResult<usize> {
    Ok(client
        .get_conversation(session, None)
        .await
        .map_err(|error| test_error(format!("GetConversation: {error}")))?
        .iter()
        .filter(|event| event.content.contains(AGENT_LINE))
        .count())
}

/// Close the terminal as an operator does, with `:q`, and require that the
/// process ends by itself. The harness's `quit_tui` kills a terminal that
/// ignored the command and still reports success; this case must see it go.
pub(super) async fn close_terminal(term: &Terminal) -> E2eResult<()> {
    press(term, Key::Escape).await?;
    tokio::time::sleep(KEY_GAP).await;
    type_text(term, ":q").await?;
    press(term, Key::Enter).await?;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while tokio::time::Instant::now() < deadline {
        if term.has_exited().await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let screen = term.screen().await.text();
    Err(test_error(format!(
        "the terminal did not close on `:q`; screen:\n{screen}"
    )))
}

/// Wait until the daemon holds the turn in flight: the session is Running and
/// the stand-in's first line is stored. A settled session here is an error:
/// the stand-in was meant to hold the turn.
async fn wait_in_flight(client: &mut DaemonClient, session: uuid::Uuid) -> E2eResult<()> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while tokio::time::Instant::now() < deadline {
        let status = session_status(client, session).await?;
        if matches!(
            status,
            Some(SessionStatus::Completed | SessionStatus::Failed)
        ) {
            return Err(test_error(format!(
                "the held turn settled as {status:?} before it was let go"
            )));
        }
        if status == Some(SessionStatus::Running) && answered_turns(client, session).await? >= 1 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(test_error(
        "the held turn never reached Running with its first line stored",
    ))
}

async fn drive(
    term: &Terminal,
    client: &mut DaemonClient,
    evidence: &mut Evidence,
    release: &Path,
) -> E2eResult<()> {
    // 1. The terminal starts, asks its first-start question and then shows
    // an empty snapshot.
    answer_first_start_prompt(term, evidence).await?;
    visible(term, "No sessions").await?;
    evidence.screen(term, "empty-snapshot").await?;

    // 2. A launch from the terminal, as an operator does it. A new home stores
    // worker_fs_isolation=enforce, so the daemon refuses it (-32602, one of
    // the fence's two codes) and leaves a Failed row, which the terminal's
    // own list then shows.
    launch_from_terminal(term, REFUSED_PROMPT).await?;
    refusal_shown(term).await?;
    evidence.screen(term, "refused-launch").await?;
    let (_, status, stop_reason) = wait_for_session(client, REFUSED_PROMPT).await?;
    let stop_reason = stop_reason.unwrap_or_default();
    let named = FENCE_REFUSALS.iter().any(|code| {
        stop_reason.starts_with(&format!(
            "provider_spawn_failed: worker_fs_isolation_{code}"
        ))
    });
    if status != SessionStatus::Failed || !named {
        return Err(test_error(format!(
            "the refused launch should leave a Failed row naming the fence, got {status:?} {stop_reason:?}"
        )));
    }
    row_shows(term, REFUSED_PROMPT, FAILED_ROW_GLYPH).await?;
    evidence.screen(term, "failed-row").await?;

    // 3. Set worker_fs_isolation to off through the terminal's own row, then
    // launch again. The stand-in holds this turn open after its first lines,
    // so the terminal is seen following a turn in flight: its row is Running
    // and the open transcript already has the stand-in's line. Then the turn
    // is let go: the rest of it arrives in the open transcript and the
    // terminal's row turns Completed, with no push event from the daemon.
    set_fence_off_in_settings(term, client, evidence).await?;
    launch_from_terminal(term, HELD_PROMPT).await?;
    let (session, _, _) = wait_for_session(client, HELD_PROMPT).await?;
    wait_in_flight(client, session).await?;
    row_shows(term, FIRST_PROMPT, RUNNING_ROW_GLYPH).await?;
    evidence.screen(term, "first-turn-running-row").await?;
    open_row(term, FIRST_PROMPT, AGENT_LINE).await?;
    evidence.screen(term, "first-turn-in-flight").await?;
    fs::write(release, "")?;
    wait_turns(client, session, 1).await?;
    visible(term, &format!("done (call 1): {FIRST_PROMPT}")).await?;
    row_shows(term, FIRST_PROMPT, COMPLETED_ROW_GLYPH).await?;
    evidence.screen(term, "first-turn-settled").await?;

    // 4. It is continued from the terminal's own composer, as an operator
    // does it. The terminal's row is Completed (checked above), so the
    // composer sends ContinueSession and not the queued-message call a
    // running session would get. Both turns are then shown, each with the
    // line the stand-in wrote back around the prompt it was given.
    if !term.screen().await.text().contains(COMPOSER_FOCUSED) {
        press(term, Key::Char('i')).await?;
    }
    visible(term, COMPOSER_FOCUSED).await?;
    type_text(term, SECOND_PROMPT).await?;
    press(term, Key::Enter).await?;
    wait_turns(client, session, 2).await?;
    both_turns_shown(term).await?;
    // The terminal's own row settles after the continued turn too.
    row_shows(term, FIRST_PROMPT, COMPLETED_ROW_GLYPH).await?;
    evidence.screen(term, "both-turns").await?;

    // 5. The palette checks availability before dispatch. The first Enter
    // must refuse the command without confirmation or an RPC error.
    client
        .get_daemon_capabilities()
        .await
        .map_err(|error| test_error(format!("GetDaemonCapabilities: {error}")))?;
    if rsi::served_methods::method_listed(client.socket_path(), "AbandonBlockedRotation")
        != Some(false)
    {
        return Err(test_error(
            "expected served_methods without AbandonBlockedRotation",
        ));
    }
    // Allow Escape to leave the composer before ':' can form an Alt chord.
    press(term, Key::Escape).await?;
    tokio::time::sleep(KEY_GAP).await;
    type_text(term, ":rotation-abandon").await?;
    visible(term, "rotation-abandon").await?;
    evidence.screen(term, "hidden-command").await?;
    press(term, Key::Enter).await?;
    visible(term, NOT_SERVED).await?;
    let screen = term.screen().await.text();
    if [
        "-32601",
        "Method not found",
        "Abandon moves this blocked rotation",
        "This daemon does not support",
    ]
    .iter()
    .any(|text| screen.contains(text))
    {
        return Err(test_error(format!(
            "the hidden command leaked a confirmation or RPC refusal; screen:\n{screen}"
        )));
    }
    evidence.screen(term, "unserved-action").await?;
    // The command went to the command line, not into the composer as a
    // third prompt: the daemon still holds exactly two answered turns.
    let answers = answered_turns(client, session).await?;
    if answers != 2 {
        return Err(test_error(format!(
            "the session should hold 2 answered turns after the unserved action, it holds {answers}"
        )));
    }
    close_terminal(term).await
}

async fn run_case(h: &mut E2eHarness, evidence: &mut Evidence) -> E2eResult<()> {
    h.phase = "first-daemon-start";
    let daemon = start_first_daemon(h)?;
    h.phase = "first-daemon-serving";
    let mut client = wait_until_serving(h).await?;
    let sessions = client
        .list_sessions()
        .await
        .map_err(|error| test_error(format!("list sessions: {error}")))?;
    if !sessions.is_empty() {
        return Err(test_error(format!(
            "a fresh daemon must start with an empty snapshot, it listed {}",
            sessions.len()
        )));
    }
    h.phase = "first-daemon-terminal";
    let term = spawn_tui(h, &daemon).await?;
    let outcome = drive(&term, &mut client, evidence, &daemon.release).await;
    // Whatever happened, a turn the stand-in still holds is let go, so no
    // stand-in outlives a failed case waiting for its file.
    let _ = fs::write(&daemon.release, "");
    h.final_screen_text = Some(term.screen().await.text());
    let _ = term.kill().await;
    client.disconnect();
    outcome?;
    h.phase = "first-daemon-stop";
    stop_first_daemon(h).await
}

#[tokio::test]
async fn test_e2e_first_daemon_launch_continue_and_unserved_action() -> E2eResult<()> {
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
        "{error}; first daemon evidence: {}",
        kept.display()
    )))
}

/// #9552: the two rows must name the right project AND have a sandbox
/// made from that project's committed tree. A path lookup by the daemon
/// associates the All projects launch with the first registered project.
async fn check_project_launch(
    term: &Terminal,
    client: &mut DaemonClient,
    project: &rsi_common::types::Project,
    query: &str,
    marker: &str,
) -> E2eResult<()> {
    launch_from_terminal(term, query).await?;
    let (id, _, _) = wait_for_session(client, query).await?;
    wait_turns(client, id, 1).await?;
    row_shows(term, query, COMPLETED_ROW_GLYPH).await?;
    let row = client.get_session(id).await?;
    assert_eq!(row.project_id, Some(project.id));
    assert_eq!(Some(&row.working_dir), project.path.as_ref());
    let sandbox = row
        .sandbox_root
        .ok_or_else(|| test_error("missing sandbox"))?;
    assert_ne!(sandbox, row.working_dir);
    assert_eq!(row.sandbox_branch, Some(format!("seed/{id}")));
    assert_eq!(fs::read_to_string(sandbox.join("fixture.txt"))?, marker);
    assert!(fs::read_to_string(sandbox.join("argv-1.txt"))?.contains(query));
    println!(
        "{query} | {} | {:?} | seed/{id} | {marker}",
        project.name, row.status
    );
    Ok(())
}

#[tokio::test]
async fn test_e2e_selected_project_and_all_projects() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let mut h = E2eHarness::for_first_daemon()?;
    let mut evidence = Evidence::from_environment()?;
    let mut daemon = start_first_daemon(&mut h)?;
    let mut client = wait_until_serving(&mut h).await?;
    // With the fence enforced the provider can record its call in the
    // sandbox, but cannot write beside its executable. Its argv there
    // also proves which checkout the provider actually ran in.
    let provider = h.home_dir.join("bin/claude");
    let script = fs::read_to_string(&provider)?;
    fs::write(
        &provider,
        script.replacen(r#"dir="$(dirname "$0")""#, "dir=.", 1),
    )?;
    let first = daemon.prepare_repository("demo", "demo HEAD")?;
    let second = daemon.prepare_repository("my repo", "other HEAD")?;
    fs::write(second.join("fixture.txt"), "local edit")?;
    let demo = client
        .create_project("demo", Some(&first), None, None)
        .await?;
    daemon.work = first;
    let term = spawn_tui(&h, &daemon).await?;
    let result: E2eResult<()> = async {
        answer_first_start_prompt(&term, &mut evidence).await?;
        visible(&term, "All projects / Sessions").await?;
        type_text(&term, " p").await?;
        visible(&term, "Workspaces").await?;
        press(&term, Key::Ctrl('n')).await?;
        visible(&term, " New Project ").await?;
        type_text(&term, "other").await?;
        press(&term, Key::Tab).await?;
        type_text(&term, &second.display().to_string()).await?;
        press(&term, Key::Enter).await?;
        visible(&term, "Saved project: other").await?;
        visible(&term, "Workspaces").await?;
        let other = client
            .list_projects()
            .await?
            .into_iter()
            .find(|p| p.name == "other")
            .ok_or_else(|| test_error("project was not saved"))?;
        assert_eq!(other.path.as_ref(), Some(&second));
        assert_ne!(demo.id, other.id);
        type_text(&term, "other").await?;
        press(&term, Key::Enter).await?;
        visible(&term, "other / Sessions").await?;
        type_text(&term, ":model claude-haiku-4-5-20251001").await?;
        press(&term, Key::Enter).await?;
        visible(&term, "haiku-4-5-20251001").await?;
        check_project_launch(&term, &mut client, &other, "other turn", "other HEAD").await?;
        evidence.screen(&term, "selected-project").await?;
        assert_eq!(
            fs::read_to_string(second.join("fixture.txt"))?,
            "local edit"
        );
        let moved = second.with_file_name("moved");
        fs::rename(&second, &moved)?;
        launch_from_terminal(&term, "missing checkout").await?;
        visible(&term, "Cannot open project \"other\"").await?;
        visible(&term, "blank missing checkout").await?;
        evidence.screen(&term, "missing-path").await?;
        fs::rename(moved, &second)?;
        press(&term, Key::Escape).await?;
        tokio::time::sleep(KEY_GAP).await;

        type_text(&term, " p").await?;
        visible(&term, "Workspaces").await?;
        visible(&term, "all projects").await?;
        press(&term, Key::Enter).await?;
        visible(&term, "All projects / Sessions").await?;
        check_project_launch(&term, &mut client, &demo, "all turn", "demo HEAD").await?;
        evidence.screen(&term, "all-projects").await?;
        assert_eq!(client.list_sessions().await?.len(), 2);
        close_terminal(&term).await
    }
    .await;
    h.final_screen_text = Some(term.screen().await.text());
    let _ = term.kill().await;
    client.disconnect();
    let stopped = stop_first_daemon(&mut h).await;
    evidence.logs(&h)?;
    if let Err(error) = result {
        return Err(test_error(format!(
            "{error}\n{}",
            h.final_screen_text.as_deref().unwrap_or_default()
        )));
    }
    stopped
}

/// #9555: submit the blank prompt with its default sandbox, leaving the
/// fresh daemon's fence on. The older case uses the direct :blank command.
#[tokio::test]
async fn test_e2e_first_daemon_prompt_launch_in_a_worktree() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let mut h = E2eHarness::for_first_daemon()?;
    let mut evidence = Evidence::from_environment()?;
    let mut daemon = start_first_daemon(&mut h)?;
    let mut client = wait_until_serving(&mut h).await?;
    daemon.work = daemon.prepare_project()?;
    let project = client
        .create_project("prompt", Some(&daemon.work), None, None)
        .await?;
    let term = spawn_tui(&h, &daemon).await?;
    let outcome = async {
        answer_first_start_prompt(&term, &mut evidence).await?;
        visible(&term, "No sessions").await?;
        // The empty list advertises n. On builds where n is NextSearchMatch,
        // use the registered BlankPrompt key and report the discrepancy.
        press(&term, Key::Char('n')).await?;
        if term
            .expect("cwd: ")
            .timeout(Duration::from_secs(2))
            .await
            .is_err()
        {
            evidence.screen(&term, "after-n").await?;
            eprintln!("n did not open the prompt, using Ctrl-N");
            press(&term, Key::Ctrl('n')).await?;
        }
        visible(&term, "cwd: ").await?;
        let query = "prompt launch";
        type_text(&term, query).await?;
        visible(&term, query).await?;
        evidence.screen(&term, "new-prompt").await?;
        // Ctrl-Enter, in the terminal's disambiguated CSI-u form.
        term.send_raw(b"\x1b[13;5u")
            .await
            .map_err(|error| test_error(format!("Ctrl-Enter: {error:?}")))?;
        let (id, _, _) = tokio::select! {
            result = wait_for_session(&mut client, query) => result?,
            Ok(_) = term.expect("Launch failed:").timeout(DEADLINE) => {
                return Err(test_error(term.screen().await.text()));
            }
        };
        wait_turns(&mut client, id, 1).await?;
        let row = client.get_session(id).await?;
        let root = h
            .socket_path
            .parent()
            .unwrap()
            .join("sandboxes")
            .join(id.to_string());
        if row.project_id != Some(project.id)
            || row.sandbox_kind != Some(SandboxKind::GitWorktree)
            || row.sandbox_root.as_ref() != Some(&root)
            || !root.join("fixture.txt").is_file()
            || client.get_daemon_config().await?["worker_fs_isolation"] != "enforce"
        {
            return Err(test_error(format!(
                "expected a fenced project worktree at {root:?}, got {row:?}"
            )));
        }
        row_shows(&term, query, COMPLETED_ROW_GLYPH).await?;
        evidence.screen(&term, "prompt-completed").await?;
        println!("prompt launch: Completed in GitWorktree under enforce");
        close_terminal(&term).await
    }
    .await;
    h.final_screen_text = Some(term.screen().await.text());
    let _ = term.kill().await;
    client.disconnect();
    let stopped = stop_first_daemon(&mut h).await;
    if let Err(error) = outcome.and(stopped) {
        let kept = evidence.keep_failure(&h, &error.to_string())?;
        return Err(test_error(format!(
            "{error}; prompt evidence: {}",
            kept.display()
        )));
    }
    evidence.logs(&h)
}
