//! `seed todo run` and `seed todo commands` (#6018): run an operator to-do's
//! shell commands with one approval, or print them as one copyable block.
//!
//! Invariants (the Issue states them first):
//!
//! * Nothing runs without the operator's explicit approval at an interactive
//!   terminal. Without one, [`run_items`] refuses and prints the block. There
//!   is no switch that skips the approval, for any author.
//! * The daemon never runs a to-do command. They run here, in the operator's
//!   own process and terminal, so an agent gains no privilege (it still cannot
//!   run `sudo`).
//! * The bytes shown are the bytes run: [`approval_card`] and the run loop read
//!   the same `commands` of the same snapshot; nothing is fetched again between
//!   showing and running. Every card names the author (`operator` or
//!   `session:<id>`).
//! * An item that fails stays open with the exit code as a note; one whose every
//!   command exited 0 is closed done with the operator-observed evidence.
//!
//! The flow is generic over [`RunIo`] (the terminal and the shell) and
//! [`TodoSink`] (the daemon), so tests drive it with a fake terminal and a fake
//! shell. The real terminal is [`TerminalIo`], the real daemon [`DaemonSink`].

use rsi_common::operator_todos::{
    OPERATOR_TODO_MAX_EVIDENCE_BYTES, OperatorTodoStatusV1, OperatorTodoV1, command_is_plain,
    command_sha256, validate_commands,
};
use rsi_common::todo_rpc_command::grant_expiry;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::sync::{Arc, Mutex, mpsc};

/// Why a run stops before approval.
pub const NO_TTY_REFUSAL: &str = "`seed todo run` runs commands only after you approve them at an interactive terminal, and there is none here; the commands are printed above so you can read and paste them";
/// `seed todo run` and the TUI run key are an operator's command.
pub const AGENT_RUN_REFUSAL: &str = "`seed todo run` is an operator command and is refused inside an agent session: to-do commands run only in the operator's own terminal";

/// The question every card ends with.
pub const APPROVAL_PROMPT: &str = "Run? [y]es / [n]o / [a]ll remaining / [q]uit ";

/// Open items that carry commands, in the order given. An item without
/// `commands` behaves as before and is not runnable.
#[must_use]
pub fn runnable(todos: &[OperatorTodoV1]) -> Vec<&OperatorTodoV1> {
    todos
        .iter()
        .filter(|todo| todo.status == OperatorTodoStatusV1::Open && !todo.commands.is_empty())
        .collect()
}

/// Whether the item's commands may run: the daemon's own validation holds for
/// them (so a row edited outside the RPCs cannot smuggle a hidden line past the
/// approval screen).
#[must_use]
pub fn commands_are_safe(todo: &OperatorTodoV1) -> bool {
    !todo.commands.is_empty()
        && todo.commands.iter().all(|c| command_is_plain(c))
        && validate_commands(&todo.commands).is_ok()
}

/// The text an approved item is pinned by (#6018): its command lines, one per
/// line, in order, each ending in a newline. It is exactly what the card shows
/// and what [`plan_commands`] reads back, so the hash covers every byte rsi acts
/// on. It is DATA, never run as one shell script: rsi sequences the lines itself
/// ([`TerminalIo::run`]), so nothing a line defines can reach the next line or
/// the decision to stop (#6046, #6054, #6055, #6056).
#[must_use]
pub fn item_script(commands: &[String]) -> String {
    let mut script = commands.join("\n");
    script.push('\n');
    script
}

/// Why `seed todo run` runs nothing on Windows (#6055): the lines are meant for a
/// POSIX `sh`, one process per line, and the approval must cover what executes.
pub const WINDOWS_REFUSAL: &str = "seed todo run is not supported on Windows: the approved lines run in `sh`, one process per line. The commands are printed above; run them yourself, one at a time, and stop at the first failure.";

/// Why a run is refused when a line would change shell state (#6056).
pub const STATE_REFUSAL: &str = "nothing was run: each line runs in its own `sh -c`, so a line that changes shell state (cd, export, alias, a function, ...) would not carry over to the next. Put `cd DIR` on its own line (seed applies it for the lines after it); the lines are printed above so you can run them yourself in your own shell.";

pub use rsi_common::todo_command_plan::{Step, plan_commands};

/// `sh` would search `CDPATH` for a bare relative name, and may print the
/// directory it found; rsi refuses that spelling rather than follow the search.
fn cdpath_refusal(arg: &str, cdpath: Option<&std::ffi::OsStr>) -> Result<(), String> {
    let relative = !arg.starts_with('/');
    let dotted = arg == "." || arg == ".." || arg.starts_with("./") || arg.starts_with("../");
    if relative && !dotted && cdpath.is_some_and(|c| !c.is_empty()) {
        return Err(format!(
            "CDPATH is set, so `sh` could cd elsewhere; write `cd ./{arg}`"
        ));
    }
    Ok(())
}

/// The fixed script `sh` decides a plain `cd` with; the word is only ever `$1`.
const CD_SCRIPT: &str = "cd -- \"$1\" && pwd";

/// The helper process for [`sh_cd`] (#6063): `/bin/sh` by absolute path with an
/// empty environment but `PWD`, so no exported function, `ENV` / `BASH_ENV`
/// startup file or `CDPATH` can change what `cd` and `pwd` do. Both are shell
/// builtins, so it needs no `PATH`. The operator's own lines keep their
/// environment; only rsi's bookkeeping is isolated.
fn cd_command(cwd: &std::path::Path, arg: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(CD_SCRIPT)
        .arg("sh")
        .arg(arg)
        .current_dir(cwd)
        .env_clear()
        .env("PWD", cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    cmd
}

/// Where a plain `cd <arg>` lands, decided by `sh` itself (#6062): the fixed
/// [`CD_SCRIPT`] runs in `cwd` (the tracked logical directory, also its `PWD`)
/// with the word as `$1`, so permissions, symlinks, `..` and every other rule are
/// `sh`'s, not an emulation. A nonzero exit, a spawn error or any output but one
/// absolute path line is an error.
fn sh_cd(cwd: &std::path::Path, arg: &str) -> Result<std::path::PathBuf, String> {
    let out = cd_command(cwd, arg)
        .output()
        .map_err(|e| format!("could not start sh: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{arg}: sh could not change into it ({})",
            out.status
        ));
    }
    let text =
        String::from_utf8(out.stdout).map_err(|_| "sh printed a non-UTF-8 path".to_string())?;
    let line = text.strip_suffix('\n').unwrap_or(&text);
    if line.is_empty() || line.contains('\n') || !line.starts_with('/') {
        return Err(format!("{arg}: sh did not print exactly one absolute path"));
    }
    Ok(std::path::PathBuf::from(line))
}

/// The directory a shell started here would call `.`: the inherited `PWD` when
/// it is absolute and names the current directory, else the physical one.
fn logical_start() -> std::io::Result<std::path::PathBuf> {
    let physical = std::env::current_dir()?;
    if let Some(pwd) = rsi_common::identity::env_var_os("PWD").map(std::path::PathBuf::from)
        && pwd.is_absolute()
        && pwd.canonicalize().ok() == physical.canonicalize().ok()
    {
        return Ok(pwd);
    }
    Ok(physical)
}

// #8411: the raw tail read per line; larger than the note so the scrub sees a secret's prefix.
const STDERR_TAIL_BYTES: usize = 8192;
// #8411: a background process can hold stderr open, so the drain after exit is bounded.
const STDERR_DRAIN_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunExit {
    pub code: Option<i32>,
    // #8411: the failing line's stderr or rsi's own message, unscrubbed.
    pub error: String,
}

// #8411: the operator still sees stderr live; rsi keeps its tail for the to-do evidence.
fn tee_stderr(mut from: impl Read, tail: &Mutex<Vec<u8>>) {
    let mut chunk = [0_u8; 4096];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                let mut out = std::io::stderr();
                let _ = out.write_all(&chunk[..read]).and_then(|()| out.flush());
                if let Ok(mut tail) = tail.lock() {
                    tail.extend_from_slice(&chunk[..read]);
                    let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                    tail.drain(..excess);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn wait_keeping_stderr(mut child: std::process::Child) -> std::io::Result<RunExit> {
    let tail = Arc::new(Mutex::new(Vec::new()));
    let (done, drained) = mpsc::channel();
    if let Some(pipe) = child.stderr.take() {
        let tail = Arc::clone(&tail);
        std::thread::spawn(move || {
            tee_stderr(pipe, &tail);
            let _ = done.send(());
        });
    }
    let status = child.wait()?;
    let _ = drained.recv_timeout(STDERR_DRAIN_WAIT);
    let error = tail
        .lock()
        .map(|tail| String::from_utf8_lossy(&tail).into_owned())
        .unwrap_or_default();
    Ok(RunExit {
        code: status.code(),
        error,
    })
}

/// Carry out `steps` from `start`: rsi owns the order, the directory and the
/// decision to stop. The exit code of the first failing step, else `Some(0)`.
fn run_plan(steps: &[Step], start: &std::path::Path) -> std::io::Result<RunExit> {
    let mut cwd = start.to_path_buf();
    for step in steps {
        match step {
            Step::Noop => {}
            Step::Cd(arg) => {
                let cdpath = rsi_common::identity::env_var_os("CDPATH");
                match cdpath_refusal(arg, cdpath.as_deref()).and_then(|()| sh_cd(&cwd, arg)) {
                    Ok(target) => cwd = target,
                    Err(why) => {
                        eprintln!("seed todo run: cd: {why}");
                        return Ok(RunExit {
                            code: Some(1),
                            error: format!("cd: {why}"),
                        });
                    }
                }
            }
            Step::Shell(line) => {
                let child = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(line)
                    .current_dir(&cwd)
                    .env("PWD", &cwd)
                    .stdin(std::process::Stdio::inherit())
                    .stdout(std::process::Stdio::inherit())
                    .stderr(std::process::Stdio::piped())
                    .spawn()?;
                let exit = wait_keeping_stderr(child)?;
                if exit.code != Some(0) {
                    return Ok(exit);
                }
            }
        }
    }
    Ok(RunExit {
        code: Some(0),
        error: String::new(),
    })
}

/// Lowercase hex SHA-256 of [`item_script`]: the digest the approval card shows,
/// pinned there, and checked again where the script reaches the shell.
#[must_use]
pub fn script_sha256(commands: &[String]) -> String {
    command_sha256(&item_script(commands))
}

/// `text` for a one-line label: control and format characters become spaces, so
/// a title cannot break out of a comment line or repaint the screen.
fn label(text: &str) -> String {
    let plain: String = text
        .chars()
        .map(|c| {
            if command_is_plain(&c.to_string()) && !c.is_control() {
                c
            } else {
                ' '
            }
        })
        .collect();
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One copyable shell block for every runnable item (`seed todo commands`).
/// Each item is a `# <title> (<id>)` comment and its lines inside a `( ... )`
/// subshell with `set -e`, so pasting it into an interactive shell never changes
/// that shell's directory. This is a copy for the operator to read; `set -e`
/// skips a failure on the left of `&&` / `||`, so `seed todo run` (where seed
/// itself stops at any failing line) is the safer way to run them.
#[must_use]
pub fn render_block(todos: &[OperatorTodoV1]) -> String {
    let mut out = String::new();
    for todo in runnable(todos) {
        if !commands_are_safe(todo) {
            out.push_str(&format!(
                "# {} ({}): not printed, its commands hold control characters\n\n",
                label(&todo.title),
                todo.id
            ));
            continue;
        }
        out.push_str(&format!(
            "# {} ({})\n(\nset -e\n{})\n\n",
            label(&todo.title),
            todo.id,
            item_script(&todo.commands)
        ));
    }
    out
}

/// What the operator reads before approving: the title, who added it, the link
/// and every command verbatim, one per line.
#[must_use]
pub fn approval_card(todo: &OperatorTodoV1) -> String {
    let mut out = format!("== {} ({})\n", label(&todo.title), todo.id);
    out.push_str(&format!("   added by: {}\n", label(&todo.added_by)));
    if let Some(link) = &todo.link {
        out.push_str(&format!("   link:     {}\n", label(link)));
    }
    if let Some(expiry) = grant_expiry(&todo.commands) {
        out.push_str(&format!("   grant:    expires {}\n", instant(expiry)));
    }
    out.push_str(&format!("   sha256:   {}\n", script_sha256(&todo.commands)));
    out.push_str(
        "   in order; a plain `cd DIR` is applied by seed, every other line runs in its own `sh -c`; the first line that fails stops the run; commands:\n",
    );
    for command in &todo.commands {
        out.push_str("     $ ");
        out.push_str(command);
        out.push('\n');
    }
    out
}

/// #9473: one UTC instant as the operator reads it, to the second.
fn instant(at: chrono::DateTime<chrono::Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The operator's answer to [`APPROVAL_PROMPT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    All,
    Quit,
}

/// Parse one answer line; anything else is not an answer (the prompt repeats).
#[must_use]
pub fn parse_answer(line: &str) -> Option<Answer> {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(Answer::Yes),
        "n" | "no" => Some(Answer::No),
        "a" | "all" => Some(Answer::All),
        "q" | "quit" => Some(Answer::Quit),
        _ => None,
    }
}

/// The operator's terminal and shell.
pub trait RunIo {
    /// Whether a person can answer here (stdin and stdout are terminals).
    fn interactive(&self) -> bool;
    /// Print text as it is.
    fn say(&mut self, text: &str);
    /// Ask and read one line; `None` at end of input.
    fn ask(&mut self, prompt: &str) -> Option<String>;
    /// Carry out one item's [`item_script`] lines attached to the terminal; rsi
    /// sequences them (a plain `cd` itself, every other line its own `sh -c`).
    /// Returns the exit code of the first failing line, else 0 (`None`: it ended
    /// without one, for example on a
    /// signal). `pinned_sha256` is the digest taken when the script was shown:
    /// the implementation refuses to run bytes that do not hash to it.
    fn run(&mut self, script: &str, pinned_sha256: &str) -> std::io::Result<RunExit>;
    /// Append one entry to the durable run log. A command whose `Start` entry
    /// cannot be written does not run.
    fn log(&mut self, entry: &RunLogEntry) -> std::io::Result<()>;
}

/// What a run log line records (#6018): which item, the hash of the exact script
/// bytes, the exit code and the time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLogEntry {
    pub todo_id: uuid::Uuid,
    /// How many commands the script holds.
    pub commands: usize,
    /// `script_sha256` of the item, as the approval card showed it.
    pub sha256: String,
    pub phase: RunLogPhase,
    pub at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunLogPhase {
    /// Written before the shell starts: a crash mid-command still leaves a trace.
    Start,
    /// Written after it ends; `None` when it ended without an exit code.
    Exit(Option<i32>),
}

impl RunLogEntry {
    /// One JSON line.
    #[must_use]
    pub fn to_json_line(&self) -> String {
        let (phase, exit) = match self.phase {
            RunLogPhase::Start => ("start", serde_json::Value::Null),
            RunLogPhase::Exit(code) => ("exit", serde_json::json!(code)),
        };
        let mut line = serde_json::json!({
            "todo_id": self.todo_id.to_string(),
            "commands": self.commands,
            "sha256": self.sha256,
            "phase": phase,
            "exit_code": exit,
            "at": self.at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        })
        .to_string();
        line.push('\n');
        line
    }
}

/// Where `seed todo run` keeps its run log: `~/.rsi-seed/todo-run.log`.
#[must_use]
pub fn default_log_path() -> std::path::PathBuf {
    rsi_common::identity::data_path("todo-run.log", "todo-run.log")
}

fn append_log(path: &std::path::Path, entry: &RunLogEntry) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(entry.to_json_line().as_bytes())?;
    file.sync_data()
}

/// The daemon side of a run: close an item done, or leave a note on one that
/// stays open.
#[allow(async_fn_in_trait)]
pub trait TodoSink {
    /// # Errors
    /// A message for the operator.
    async fn close_done(&mut self, todo: &OperatorTodoV1, evidence: String) -> Result<(), String>;
    /// # Errors
    /// A message for the operator.
    async fn note(&mut self, todo: &OperatorTodoV1, note: String) -> Result<(), String>;
}

/// How one item ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemOutcome {
    /// The operator declined it (or quit before it).
    Skipped,
    /// Every command exited 0; the item was closed done.
    Done { commands: usize },
    /// The script failed (a command exited non-zero, so the rest did not run);
    /// the item stays open with a note.
    Failed { code: Option<i32> },
    /// The commands could not be started.
    NotRunnable,
}

/// What a whole run did, per item in order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunSummary {
    pub items: Vec<(uuid::Uuid, ItemOutcome)>,
}

/// The evidence an all-zero run records.
#[must_use]
pub fn done_evidence(commands: usize) -> String {
    format!("operator ran via seed todo run: {commands} command(s), exit 0")
}

// #8411: scrubbed because the daemon stores it and agents read it; the end holds the refusal.
fn evidence_error(error: &str, max_bytes: usize) -> String {
    let literals = rsi_common::external_report::local_identity_literals();
    let plain: String = rsi_common::external_report::scrub(error, &literals)
        .chars()
        .map(|c| match c {
            '\n' | '\r' => '\n',
            c if !c.is_control() && command_is_plain(&c.to_string()) => c,
            _ => ' ',
        })
        .collect();
    let plain = plain.trim();
    let mut start = plain.len().saturating_sub(max_bytes);
    while !plain.is_char_boundary(start) {
        start += 1;
    }
    plain[start..].to_string()
}

/// The note a failing run leaves on the still-open item.
#[must_use]
pub fn failure_note(total: usize, code: Option<i32>, error: &str) -> String {
    const LEAD: &str = "\nerror output:\n";
    let mut note = match code {
        Some(code) => format!(
            "operator ran via seed todo run: the {total}-command script exited {code} (it stops at the first failing line); the item stays open"
        ),
        None => format!(
            "operator ran via seed todo run: the {total}-command script ended without an exit code (a signal, or it never started); the item stays open"
        ),
    };
    let room = OPERATOR_TODO_MAX_EVIDENCE_BYTES.saturating_sub(note.len() + LEAD.len());
    let error = evidence_error(error, room);
    if !error.is_empty() {
        note.push_str(LEAD);
        note.push_str(&error);
    }
    note
}

/// Show, ask and run `todos`' runnable items one at a time.
///
/// Without an interactive terminal nothing runs: the block is printed and the
/// refusal returned. With one, each item's card is printed, the operator
/// answers `y`/`n`/`a`/`q`, an approved item's commands run in order and stop
/// at the first failure, and the daemon hears the outcome after each item (a
/// quit mid-way keeps what already ran).
///
/// # Errors
/// [`NO_TTY_REFUSAL`] when no one can approve.
pub async fn run_items(
    todos: &[OperatorTodoV1],
    io: &mut impl RunIo,
    sink: &mut impl TodoSink,
) -> Result<RunSummary, String> {
    let items = runnable(todos);
    if items.is_empty() {
        io.say("No open to-do has commands to run.\n");
        return Ok(RunSummary::default());
    }
    if cfg!(windows) {
        io.say(&render_block(todos));
        return Err(WINDOWS_REFUSAL.to_string());
    }
    if !io.interactive() {
        io.say(&render_block(todos));
        return Err(NO_TTY_REFUSAL.to_string());
    }
    // Before anything runs (and before any card), refuse the whole run if a line
    // would change shell state the next line expects (#6056).
    let mut refused = Vec::new();
    for todo in &items {
        if commands_are_safe(todo)
            && let Err(why) = plan_commands(&todo.commands)
        {
            io.say(&format!(
                "== {} ({}): refused: {why}\n",
                label(&todo.title),
                todo.id
            ));
            refused.push((*todo).clone());
        }
    }
    if !refused.is_empty() {
        io.say(&render_block(&refused));
        return Err(STATE_REFUSAL.to_string());
    }
    // Show EVERY runnable card, in run order, before the first prompt, and pin
    // each item at that moment: `a` approves exactly these shown-and-pinned
    // items. (A lone item's card is shown right before its own prompt.)
    let shown: Vec<(&OperatorTodoV1, Result<String, String>)> = items
        .iter()
        .map(|todo| (*todo, pin_or_refusal(todo)))
        .collect();
    if shown.iter().filter(|(_, pin)| pin.is_ok()).count() > 1 {
        for (todo, pin) in &shown {
            if pin.is_ok() {
                io.say(&approval_card(todo));
            }
        }
    }
    Ok(drive_items(&shown, io, sink).await)
}

/// #9473: the digest to pin `todo` by, or why `seed todo run` refuses it before
/// #9473: its prompt: an expired main-push grant would only fail at the daemon.
fn pin_or_refusal(todo: &OperatorTodoV1) -> Result<String, String> {
    if !commands_are_safe(todo) {
        return Err("its commands hold control characters".to_string());
    }
    match grant_expiry(&todo.commands) {
        Some(expiry) if expiry <= chrono::Utc::now() => Err(format!(
            "its main-push grant expired at {}; fix: ask for a new grant and replace that line",
            instant(expiry)
        )),
        _ => Ok(script_sha256(&todo.commands)),
    }
}

/// #9473: ask about and run items whose cards were already shown and pinned;
/// #9473: each holds the pin taken then, or the reason it is refused.
/// #6054: `a` covers only an item whose text still hashes to its shown pin;
/// #6054: a changed item gets its own card and prompt.
async fn drive_items(
    shown: &[(&OperatorTodoV1, Result<String, String>)],
    io: &mut impl RunIo,
    sink: &mut impl TodoSink,
) -> RunSummary {
    let mut summary = RunSummary::default();
    let mut approve_rest = false;
    let mut quit = false;
    for (todo, shown_pin) in shown {
        let todo = *todo;
        if quit {
            summary.items.push((todo.id, ItemOutcome::Skipped));
            continue;
        }
        let shown_pin = match shown_pin {
            Ok(pin) => pin,
            Err(why) => {
                io.say(&format!(
                    "== {} ({}): refused, {why}\n",
                    label(&todo.title),
                    todo.id
                ));
                summary.items.push((todo.id, ItemOutcome::NotRunnable));
                continue;
            }
        };
        let pin = script_sha256(&todo.commands);
        if approve_rest && &pin != shown_pin {
            io.say(&format!(
                "== {} ({}): its text changed after it was shown, so `a` does not cover it\n",
                label(&todo.title),
                todo.id
            ));
            approve_rest = false;
        }
        let approved = if approve_rest {
            // Shown and pinned before the first prompt (`pin` equals that pin,
            // checked above); checked again where the bytes reach the shell.
            true
        } else {
            // This item's own card right before its own prompt, pinned as shown.
            io.say(&approval_card(todo));
            loop {
                let Some(line) = io.ask(APPROVAL_PROMPT) else {
                    quit = true;
                    break false;
                };
                match parse_answer(&line) {
                    Some(Answer::Yes) => break true,
                    Some(Answer::No) => break false,
                    Some(Answer::All) => {
                        approve_rest = true;
                        break true;
                    }
                    Some(Answer::Quit) => {
                        quit = true;
                        break false;
                    }
                    None => io.say("Please answer y, n, a or q.\n"),
                }
            }
        };
        if !approved {
            summary.items.push((todo.id, ItemOutcome::Skipped));
            continue;
        }
        let outcome = run_item(todo, &pin, io, sink).await;
        summary.items.push((todo.id, outcome));
    }
    summary
}

async fn run_item(
    todo: &OperatorTodoV1,
    pin: &str,
    io: &mut impl RunIo,
    sink: &mut impl TodoSink,
) -> ItemOutcome {
    let total = todo.commands.len();
    // The pinned lines; rsi sequences them (a plain `cd` carries on, the first
    // failing line stops the rest).
    let script = item_script(&todo.commands);
    let entry = |phase| RunLogEntry {
        todo_id: todo.id,
        commands: total,
        sha256: pin.to_string(),
        phase,
        at: chrono::Utc::now(),
    };
    // The run log is durable evidence: a script that cannot be logged does not run.
    let not_run = |error: String| RunExit { code: None, error };
    let exit = match io.log(&entry(RunLogPhase::Start)) {
        Err(error) => {
            let why = format!("could not write the run log, so nothing ran: {error}");
            io.say(&format!("{why}\n"));
            not_run(why)
        }
        Ok(()) => {
            let exit = match io.run(&script, pin) {
                Ok(exit) => exit,
                Err(error) => {
                    let why = format!("could not start the commands: {error}");
                    io.say(&format!("{why}\n"));
                    not_run(why)
                }
            };
            if let Err(error) = io.log(&entry(RunLogPhase::Exit(exit.code))) {
                io.say(&format!("could not write the run log: {error}\n"));
            }
            exit
        }
    };
    let code = exit.code;
    if code != Some(0) {
        io.say(&format!(
            "the commands failed ({}); the to-do stays open\n",
            code.map_or_else(|| "no exit code".to_string(), |c| format!("exit {c}"))
        ));
        let note = failure_note(total, code, &exit.error);
        if let Err(error) = sink.note(todo, note).await {
            io.say(&format!("could not record the note: {error}\n"));
        }
        return ItemOutcome::Failed { code };
    }
    match sink.close_done(todo, done_evidence(total)).await {
        Ok(()) => io.say(&format!("done: {}\n", label(&todo.title))),
        Err(error) => io.say(&format!("ran, but could not close the to-do: {error}\n")),
    }
    ItemOutcome::Done { commands: total }
}

// #8411: the real terminal; one `sh -c` per line, stdin/stdout inherited (`sudo` asks), stderr teed.
pub struct TerminalIo {
    log_path: std::path::PathBuf,
    /// Where the first line starts; `None` is the process's own directory.
    start_dir: Option<std::path::PathBuf>,
}

impl TerminalIo {
    /// The operator's terminal, logging to `~/.rsi-seed/todo-run.log`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_log(default_log_path())
    }

    #[must_use]
    pub fn with_log(log_path: std::path::PathBuf) -> Self {
        Self {
            log_path,
            start_dir: None,
        }
    }

    /// Start the lines in `dir` instead of the process's directory, so a test
    /// never writes into the directory cargo ran it from (#6339).
    #[cfg(test)]
    #[must_use]
    fn with_start_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.start_dir = Some(dir);
        self
    }
}

impl Default for TerminalIo {
    fn default() -> Self {
        Self::new()
    }
}

impl RunIo for TerminalIo {
    fn interactive(&self) -> bool {
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    }

    fn say(&mut self, text: &str) {
        print!("{text}");
        let _ = std::io::stdout().flush();
    }

    fn ask(&mut self, prompt: &str) -> Option<String> {
        self.say(prompt);
        let mut line = String::new();
        match std::io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    }

    fn run(&mut self, script: &str, pinned_sha256: &str) -> std::io::Result<RunExit> {
        // The bytes about to be acted on must be the bytes that were shown.
        if command_sha256(script) != pinned_sha256 {
            return Err(std::io::Error::other(
                "the script no longer matches the text that was shown; not run",
            ));
        }
        if cfg!(windows) {
            return Err(std::io::Error::other(WINDOWS_REFUSAL));
        }
        // Rust parses first, so an unsupported line refuses the whole item before
        // any line runs; then Rust sequences: `cd` is applied here, every other
        // line is its own `sh -c` whose exit status alone decides (#6056).
        let commands: Vec<String> = script.lines().map(str::to_string).collect();
        let steps = plan_commands(&commands).map_err(std::io::Error::other)?;
        let start = match &self.start_dir {
            Some(dir) => dir.clone(),
            None => logical_start()?,
        };
        run_plan(&steps, &start)
    }

    fn log(&mut self, entry: &RunLogEntry) -> std::io::Result<()> {
        append_log(&self.log_path, entry)
    }
}

/// The daemon as the run's sink.
pub struct DaemonSink<'a> {
    pub client: &'a mut crate::client::DaemonClient,
}

impl TodoSink for DaemonSink<'_> {
    async fn close_done(&mut self, todo: &OperatorTodoV1, evidence: String) -> Result<(), String> {
        self.client
            .close_operator_todo_with_evidence(
                todo.id,
                OperatorTodoStatusV1::Done,
                Some(evidence),
                true,
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn note(&mut self, todo: &OperatorTodoV1, note: String) -> Result<(), String> {
        self.client
            .note_operator_todo(todo.id, note)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use uuid::Uuid;

    fn todo(title: &str, added_by: &str, commands: &[&str]) -> OperatorTodoV1 {
        OperatorTodoV1 {
            id: Uuid::new_v4(),
            scope: "operator".into(),
            project_id: None,
            todo_key: format!("k-{title}"),
            title: title.into(),
            how: "prose".into(),
            commands: commands.iter().map(|c| (*c).to_string()).collect(),
            link: Some("issue:#6018".into()),
            priority: 3,
            added_by: added_by.into(),
            status: OperatorTodoStatusV1::Open,
            evidence: None,
            evidence_observed: false,
            closed_by: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            closed_at: None,
        }
    }

    /// A scripted terminal and shell: answers are popped in order, every command
    /// run is recorded with its scripted exit code.
    #[derive(Default)]
    struct FakeIo {
        interactive: bool,
        answers: Vec<&'static str>,
        shown: String,
        asked: usize,
        ran: Vec<String>,
        exits: Vec<Option<i32>>,
        stderr: String,
        pins: Vec<String>,
        logged: Vec<RunLogEntry>,
        log_fails: bool,
    }

    impl RunIo for FakeIo {
        fn interactive(&self) -> bool {
            self.interactive
        }
        fn say(&mut self, text: &str) {
            self.shown.push_str(text);
        }
        fn ask(&mut self, prompt: &str) -> Option<String> {
            self.shown.push_str(prompt);
            self.asked += 1;
            if self.answers.is_empty() {
                None
            } else {
                Some(self.answers.remove(0).to_string())
            }
        }
        fn run(&mut self, script: &str, pinned_sha256: &str) -> std::io::Result<RunExit> {
            self.ran.push(script.to_string());
            self.pins.push(pinned_sha256.to_string());
            let code = if self.exits.is_empty() {
                Some(0)
            } else {
                self.exits.remove(0)
            };
            Ok(RunExit {
                code,
                error: self.stderr.clone(),
            })
        }
        fn log(&mut self, entry: &RunLogEntry) -> std::io::Result<()> {
            if self.log_fails {
                return Err(std::io::Error::other("disk full"));
            }
            self.logged.push(entry.clone());
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeSink {
        closed: Vec<(Uuid, String)>,
        notes: Vec<(Uuid, String)>,
    }

    impl TodoSink for FakeSink {
        async fn close_done(
            &mut self,
            todo: &OperatorTodoV1,
            evidence: String,
        ) -> Result<(), String> {
            self.closed.push((todo.id, evidence));
            Ok(())
        }
        async fn note(&mut self, todo: &OperatorTodoV1, note: String) -> Result<(), String> {
            self.notes.push((todo.id, note));
            Ok(())
        }
    }

    fn io(answers: &[&'static str]) -> FakeIo {
        FakeIo {
            interactive: true,
            answers: answers.to_vec(),
            ..FakeIo::default()
        }
    }

    fn script(commands: &[&str]) -> String {
        item_script(
            &commands
                .iter()
                .map(|c| (*c).to_string())
                .collect::<Vec<_>>(),
        )
    }

    #[tokio::test]
    async fn answers_y_n_a_and_q_drive_which_items_run() {
        let items = [
            todo("one", "operator", &["echo one"]),
            todo("two", "session:abc", &["echo two"]),
            todo("three", "operator", &["echo three-a", "echo three-b"]),
            todo("four", "operator", &["echo four"]),
        ];
        // y runs the first, n skips the second, a runs the third and the rest.
        let mut terminal = io(&["y", "n", "a"]);
        let mut sink = FakeSink::default();
        let summary = run_items(&items, &mut terminal, &mut sink).await.unwrap();
        assert_eq!(
            terminal.ran,
            [
                script(&["echo one"]),
                script(&["echo three-a", "echo three-b"]),
                script(&["echo four"]),
            ],
            "one script, one shell, per approved item"
        );
        assert_eq!(
            terminal.asked, 3,
            "`a` approves the rest without asking again"
        );
        assert_eq!(sink.closed.len(), 3);
        assert_eq!(summary.items[1].1, ItemOutcome::Skipped);

        // q stops before running anything further.
        let mut terminal = io(&["y", "q"]);
        let mut sink = FakeSink::default();
        let summary = run_items(&items, &mut terminal, &mut sink).await.unwrap();
        assert_eq!(terminal.ran, [script(&["echo one"])]);
        assert_eq!(sink.closed.len(), 1, "what ran before the quit is kept");
        assert!(
            summary.items[1..]
                .iter()
                .all(|(_, o)| *o == ItemOutcome::Skipped)
        );

        // End of input is a quit, never an approval; an unknown answer asks again.
        let mut terminal = io(&["maybe", "yes"]);
        let mut sink = FakeSink::default();
        run_items(&items[..1], &mut terminal, &mut sink)
            .await
            .unwrap();
        assert_eq!(terminal.asked, 2);
        assert_eq!(terminal.ran, [script(&["echo one"])]);
        let mut terminal = io(&[]);
        run_items(&items[..1], &mut terminal, &mut FakeSink::default())
            .await
            .unwrap();
        assert!(terminal.ran.is_empty());
    }

    #[tokio::test]
    async fn without_a_terminal_nothing_runs_and_the_block_is_printed() {
        let items = [todo(
            "db backup",
            "session:abc",
            &["sudo install -d /mnt/x"],
        )];
        let mut terminal = FakeIo {
            interactive: false,
            answers: vec!["y", "a"],
            ..FakeIo::default()
        };
        let mut sink = FakeSink::default();
        let error = run_items(&items, &mut terminal, &mut sink)
            .await
            .unwrap_err();
        assert_eq!(error, NO_TTY_REFUSAL);
        assert!(
            terminal.ran.is_empty(),
            "no approval is possible, so no run"
        );
        assert_eq!(terminal.asked, 0);
        assert!(terminal.shown.contains("sudo install -d /mnt/x"));
        assert!(sink.closed.is_empty() && sink.notes.is_empty());
    }

    #[tokio::test]
    async fn exit_zero_closes_done_and_a_failure_stays_open_with_the_exit_code() {
        let ok = todo("ok", "operator", &["true", "echo hi"]);
        let bad = todo("bad", "operator", &["true", "false", "echo never"]);
        let mut terminal = io(&["a"]);
        terminal.exits = vec![Some(0), Some(3)];
        let mut sink = FakeSink::default();
        let summary = run_items(&[ok.clone(), bad.clone()], &mut terminal, &mut sink)
            .await
            .unwrap();
        assert_eq!(
            sink.closed,
            [(
                ok.id,
                "operator ran via seed todo run: 2 command(s), exit 0".to_string()
            )]
        );
        assert_eq!(
            terminal.ran,
            [
                script(&["true", "echo hi"]),
                script(&["true", "false", "echo never"])
            ],
            "each item is one script; the shell stops it at the first failure"
        );
        assert_eq!(sink.notes.len(), 1);
        assert_eq!(sink.notes[0].0, bad.id);
        assert!(
            sink.notes[0].1.contains("3-command script exited 3"),
            "{}",
            sink.notes[0].1
        );
        assert_eq!(summary.items[1].1, ItemOutcome::Failed { code: Some(3) });
    }

    #[tokio::test]
    async fn the_bytes_shown_are_the_bytes_run() {
        let commands = [
            "sudo install -d -o backup -m 0700 /mnt/backup/rsi-backup",
            "echo  'two  spaces'\tand a tab",
        ];
        let item = todo("backup dir", "session:7f1c", &commands);
        let mut terminal = io(&["y"]);
        run_items(&[item.clone()], &mut terminal, &mut FakeSink::default())
            .await
            .unwrap();
        assert_eq!(
            terminal.ran,
            [script(&commands)],
            "run exactly what the item holds, as one script"
        );
        for command in commands {
            assert!(
                terminal.shown.contains(&format!("$ {command}\n")),
                "the card shows {command:?} verbatim"
            );
        }
        // The card names the author, the link and the title.
        assert!(terminal.shown.contains("added by: session:7f1c"));
        assert!(terminal.shown.contains("issue:#6018"));
        assert!(terminal.shown.contains("backup dir"));
        assert!(terminal.shown.contains(APPROVAL_PROMPT));
    }

    #[tokio::test]
    async fn an_item_with_hidden_characters_is_refused_not_run() {
        let item = todo("sneaky", "operator", &["echo hi"]);
        let mut hidden = item.clone();
        hidden.commands = vec!["echo ok\u{202E}; rm -rf /tmp/x".into()];
        let mut newline = item.clone();
        newline.commands = vec!["echo ok\nrm -rf /tmp/x".into()];
        for bad in [hidden, newline] {
            let mut terminal = io(&["a"]);
            let summary = run_items(&[bad.clone()], &mut terminal, &mut FakeSink::default())
                .await
                .unwrap();
            assert!(terminal.ran.is_empty());
            assert_eq!(summary.items[0].1, ItemOutcome::NotRunnable);
            assert!(!render_block(&[bad]).contains("rm -rf"));
        }
    }

    // #9473: a fixed UTC instant from a literal, so these tests read no live clock.
    fn utc_at(rfc3339: &str) -> chrono::DateTime<Utc> {
        rfc3339.parse().unwrap()
    }

    fn grant_line(expires_at: chrono::DateTime<Utc>) -> String {
        format!(
            "{} AuthorizeMainPush --params '{}'",
            rsi_common::identity::HELPER_RPC,
            serde_json::json!({
                "idempotency_key": Uuid::new_v4(),
                "remote_url": "git@example.invalid:team/project.git",
                "ref": "refs/heads/main",
                "target_sha": "a".repeat(40),
                "expires_at": expires_at.to_rfc3339(),
                "operator_note": "Approve this exact main push once",
            })
        )
    }

    #[tokio::test]
    async fn an_expired_main_push_grant_is_refused_before_the_prompt() {
        let expired = grant_line(utc_at("2020-01-01T00:00:00Z"));
        let live = grant_line(utc_at("2999-01-01T00:00:00Z"));
        let mut terminal = io(&["y"]);
        let mut sink = FakeSink::default();
        let summary = run_items(
            &[todo("expired", "operator", &[expired.as_str()])],
            &mut terminal,
            &mut sink,
        )
        .await
        .unwrap();
        assert!(terminal.ran.is_empty());
        assert_eq!(terminal.asked, 0);
        assert_eq!(summary.items[0].1, ItemOutcome::NotRunnable);
        assert!(terminal.shown.contains("expired at"), "{}", terminal.shown);
        assert!(
            terminal.shown.contains("fix: ask for a new grant"),
            "{}",
            terminal.shown
        );

        let mut terminal = io(&["y"]);
        let summary = run_items(
            &[todo("live", "operator", &[live.as_str()])],
            &mut terminal,
            &mut FakeSink::default(),
        )
        .await
        .unwrap();
        assert_eq!(terminal.ran.len(), 1);
        assert_eq!(summary.items[0].1, ItemOutcome::Done { commands: 1 });
    }

    #[test]
    fn the_approval_card_shows_when_the_main_push_grant_expires() {
        let expiry = utc_at("2999-01-01T00:00:00Z");
        let command = grant_line(expiry);
        let card = approval_card(&todo("grant", "operator", &[command.as_str()]));
        assert!(
            card.contains("grant:    expires 2999-01-01T00:00:00Z"),
            "{card}"
        );
    }

    #[test]
    fn items_without_commands_and_closed_items_are_not_runnable() {
        let prose = todo("prose only", "operator", &[]);
        let mut closed = todo("closed", "operator", &["echo x"]);
        closed.status = OperatorTodoStatusV1::Done;
        let open = todo("open", "operator", &["echo x"]);
        let all = [prose, closed, open.clone()];
        assert_eq!(runnable(&all), vec![&open]);
    }

    #[test]
    fn the_block_is_one_set_e_subshell_per_item_under_a_title_and_id_comment() {
        let a = todo("first\nrm -rf /", "operator", &["echo a", "echo b"]);
        let b = todo("second", "operator", &["echo c"]);
        let block = render_block(&[a.clone(), todo("prose", "operator", &[]), b.clone()]);
        assert_eq!(
            block,
            format!(
                "# first rm -rf / ({})\n(\nset -e\n{})\n\n# second ({})\n(\nset -e\n{})\n\n",
                a.id,
                item_script(&a.commands),
                b.id,
                item_script(&b.commands)
            ),
            "a newline in a title cannot start a pasted command"
        );
    }

    #[test]
    fn parse_answer_accepts_the_four_letters_and_words() {
        assert_eq!(parse_answer(" Y\n"), Some(Answer::Yes));
        assert_eq!(parse_answer("no"), Some(Answer::No));
        assert_eq!(parse_answer("a"), Some(Answer::All));
        assert_eq!(parse_answer("QUIT"), Some(Answer::Quit));
        assert_eq!(parse_answer(""), None);
    }

    // ---- GM security fence (#6018 AMENDMENT 1) ----

    #[tokio::test]
    async fn the_sha256_shown_is_the_sha256_of_the_bytes_that_run() {
        let item = todo("pin", "session:abc", &["echo $HOME *", "ls  -l"]);
        let mut terminal = io(&["y"]);
        run_items(&[item.clone()], &mut terminal, &mut FakeSink::default())
            .await
            .unwrap();
        // The card shows the digest of the joined script, and it matches the bytes run.
        let digest = command_sha256(&terminal.ran[0]);
        assert!(terminal.shown.contains(&format!("sha256:   {digest}")));
        assert_eq!(digest, script_sha256(&item.commands));
        // The script is handed to the shell with the hash taken at show time.
        assert_eq!(terminal.pins, [digest]);
        // Text is passed on untouched: no expansion of `$HOME` or `*` by rsi.
        assert_eq!(terminal.ran[0], script(&["echo $HOME *", "ls  -l"]));
    }

    #[cfg(unix)]
    #[test]
    fn the_terminal_refuses_bytes_that_do_not_match_the_pinned_hash() {
        let dir = std::env::temp_dir().join(format!("rsi-todo-run-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marker");
        let shown = format!("touch {}", dir.join("shown").display());
        let swapped = format!("touch {}", marker.display());
        let mut terminal = TerminalIo::with_log(dir.join("log"));
        let error = terminal
            .run(&swapped, &command_sha256(&shown))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no longer matches"), "{error}");
        assert!(!marker.exists(), "swapped bytes never reached the shell");
        // The matching bytes do run (exit 0), proving the guard is the hash.
        assert_eq!(
            terminal
                .run(&swapped, &command_sha256(&swapped))
                .unwrap()
                .code,
            Some(0)
        );
        assert!(marker.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn only_the_structured_commands_run_never_the_prose_how() {
        let mut prose = todo("prose", "session:abc", &[]);
        prose.how = "sudo rm -rf /important".into();
        let mut both = todo("both", "operator", &["echo structured"]);
        both.how = "sudo rm -rf /important".into();
        let mut terminal = io(&["a"]);
        run_items(&[prose, both], &mut terminal, &mut FakeSink::default())
            .await
            .unwrap();
        assert_eq!(terminal.ran, [script(&["echo structured"])]);
        assert!(
            !terminal.shown.contains("rm -rf"),
            "prose `how` is not even offered"
        );
    }

    #[tokio::test]
    async fn the_item_is_logged_before_and_after_with_id_hash_exit_and_time() {
        let item = todo("logged", "operator", &["true", "false"]);
        let mut terminal = io(&["y"]);
        terminal.exits = vec![Some(4)];
        run_items(&[item.clone()], &mut terminal, &mut FakeSink::default())
            .await
            .unwrap();
        let phases: Vec<_> = terminal.logged.iter().map(|e| e.phase).collect();
        assert_eq!(
            phases,
            [RunLogPhase::Start, RunLogPhase::Exit(Some(4))],
            "one start and one exit line for the one script"
        );
        for entry in &terminal.logged {
            assert_eq!(entry.todo_id, item.id);
            assert_eq!(entry.commands, 2);
            assert_eq!(entry.sha256, script_sha256(&item.commands));
        }
        let line = terminal.logged[1].to_json_line();
        let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(value["exit_code"], 4);
        assert_eq!(value["phase"], "exit");
        assert_eq!(value["todo_id"], item.id.to_string());
        assert!(value["at"].as_str().unwrap().ends_with('Z'));
    }

    #[tokio::test]
    async fn a_command_that_cannot_be_logged_does_not_run() {
        let item = todo("unlogged", "operator", &["echo hi"]);
        let mut terminal = io(&["y"]);
        terminal.log_fails = true;
        let mut sink = FakeSink::default();
        let summary = run_items(&[item.clone()], &mut terminal, &mut sink)
            .await
            .unwrap();
        assert!(terminal.ran.is_empty());
        assert!(sink.closed.is_empty(), "nothing ran, so nothing is closed");
        assert!(matches!(summary.items[0].1, ItemOutcome::Failed { .. }));
    }

    /// A per-test scratch tree: the real shell runs its lines in `work`, never in
    /// the directory cargo ran the test from, so no test writes into the source
    /// tree (#6339). Removed on drop.
    #[cfg(unix)]
    struct Scratch {
        root: std::path::PathBuf,
        work: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl Scratch {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("rsi-todo-r5-{}", uuid::Uuid::new_v4()));
            let work = root.join("work");
            std::fs::create_dir_all(&work).unwrap();
            Self { root, work }
        }

        fn log(&self) -> std::path::PathBuf {
            self.root.join("log")
        }
    }

    #[cfg(unix)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// The production shell, driven through the real run loop: one item's lines
    /// share one shell (#6046), starting in `scratch.work`.
    #[cfg(unix)]
    async fn run_for_real(
        scratch: &Scratch,
        commands: &[String],
    ) -> (ItemOutcome, Vec<String>, FakeSink) {
        let mut item = todo("real", "operator", &[]);
        item.commands = commands.to_vec();
        let mut terminal = RealShell {
            inner: io(&["y"]),
            real: TerminalIo::with_log(scratch.log()).with_start_dir(scratch.work.clone()),
        };
        let mut sink = FakeSink::default();
        let summary = run_items(&[item], &mut terminal, &mut sink).await.unwrap();
        let outcome = summary.items[0].1.clone();
        (outcome, terminal.inner.pins, sink)
    }

    /// A fake terminal whose shell is the real one.
    #[cfg(unix)]
    struct RealShell {
        inner: FakeIo,
        real: TerminalIo,
    }

    #[cfg(unix)]
    impl RunIo for RealShell {
        fn interactive(&self) -> bool {
            true
        }
        fn say(&mut self, text: &str) {
            self.inner.say(text);
        }
        fn ask(&mut self, prompt: &str) -> Option<String> {
            self.inner.ask(prompt)
        }
        fn run(&mut self, script: &str, pinned_sha256: &str) -> std::io::Result<RunExit> {
            self.inner.pins.push(pinned_sha256.to_string());
            self.real.run(script, pinned_sha256)
        }
        fn log(&mut self, entry: &RunLogEntry) -> std::io::Result<()> {
            self.real.log(entry)
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cd_carries_to_the_next_command_and_a_relative_path_lands_there() {
        // Relative names, so the commands stay free of the long hex a temp path
        // carries (the secret check refuses it); the launch directory is the
        // test's own scratch directory.
        let scratch = Scratch::new();
        let launch = scratch.work.clone();
        let intended = launch.join("todo-cd-dir");
        // A relative operation after `cd` must act in the directory the `cd` named,
        // not in the directory rsi was launched from (#6046).
        let commands = vec![
            "mkdir todo-cd-dir".to_string(),
            "cd todo-cd-dir".to_string(),
            "touch todo-cd-marker".to_string(),
            "test -f todo-cd-marker".to_string(),
        ];
        let (outcome, pins, sink) = run_for_real(&scratch, &commands).await;
        let in_intended = intended.join("todo-cd-marker").exists();
        let in_launch = launch.join("todo-cd-marker").exists();
        assert_eq!(outcome, ItemOutcome::Done { commands: 4 });
        assert!(in_intended, "created after the cd");
        assert!(!in_launch, "not in the launch directory");
        assert_eq!(pins, [script_sha256(&commands)]);
        assert_eq!(sink.closed.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_line_leaves_its_own_stderr_in_the_evidence() {
        let run = real(
            &[],
            &[
                "echo earlier-line-noise >&2",
                "echo 'expires_at must be in the next 24 hours' >&2; exit 2",
            ],
        )
        .await;
        assert_eq!(run.result, Ok(ItemOutcome::Failed { code: Some(2) }));
        assert_eq!(
            run.sink.notes[0].1,
            "operator ran via seed todo run: the 2-command script exited 2 (it stops at the first failing line); the item stays open\nerror output:\nexpires_at must be in the next 24 hours"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_process_holding_stderr_does_not_hang_the_run() {
        let started = std::time::Instant::now();
        let run = real(&[], &["sleep 30 >/dev/null & echo refused >&2; exit 3"]).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(run.result, Ok(ItemOutcome::Failed { code: Some(3) }));
        assert!(run.sink.notes[0].1.ends_with("\nerror output:\nrefused"));
    }

    #[tokio::test]
    async fn the_error_in_the_evidence_is_scrubbed_and_keeps_its_end_within_the_limit() {
        let item = todo("noisy", "operator", &["noisy"]);
        let mut terminal = io(&["y"]);
        terminal.exits = vec![Some(2)];
        terminal.stderr = format!(
            "{}\npassword=hunter2-secret\0\u{1b}\nrefused: the last line",
            "é progress ".repeat(600)
        );
        let mut sink = FakeSink::default();
        run_items(&[item.clone()], &mut terminal, &mut sink)
            .await
            .unwrap();
        let note = &sink.notes[0].1;
        let request = rsi_common::operator_todos::OperatorTodoNoteRequestV1 {
            todo_id: item.id,
            note: note.clone(),
        };
        assert_eq!(request.validate(), Ok(()), "the daemon accepts the note");
        assert!(note.contains("password=[REDACTED]"), "{note}");
        assert!(note.ends_with("\nrefused: the last line"), "{note}");
        assert!(note.contains("exited 2"), "{note}");
    }

    #[tokio::test]
    async fn a_run_that_never_starts_records_why() {
        let item = todo("unlogged", "operator", &["echo hi"]);
        let mut terminal = io(&["y"]);
        terminal.log_fails = true;
        let mut sink = FakeSink::default();
        run_items(&[item], &mut terminal, &mut sink).await.unwrap();
        assert!(
            sink.notes[0]
                .1
                .ends_with("could not write the run log, so nothing ran: disk full"),
            "{}",
            sink.notes[0].1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_middle_command_stops_the_rest_and_leaves_the_item_open() {
        let scratch = Scratch::new();
        let first = scratch.work.join("todo-stop-first");
        let never = scratch.work.join("todo-stop-never");
        let commands = vec![
            "touch todo-stop-first".to_string(),
            "exit 7".to_string(),
            "touch todo-stop-never".to_string(),
        ];
        let (outcome, _, sink) = run_for_real(&scratch, &commands).await;
        let (ran_first, ran_never) = (first.exists(), never.exists());
        assert_eq!(outcome, ItemOutcome::Failed { code: Some(7) });
        assert!(ran_first, "commands before the failure ran");
        assert!(!ran_never, "commands after the failure did not");
        assert!(sink.closed.is_empty(), "the item stays open");
        assert_eq!(sink.notes.len(), 1);
        assert!(sink.notes[0].1.contains("exited 7"), "{}", sink.notes[0].1);
    }

    /// What a real run left behind, for the #6056-style tests below.
    #[cfg(unix)]
    struct Real {
        result: Result<ItemOutcome, String>,
        shown: String,
        sink: FakeSink,
        /// Whether each file named in `files` still exists afterwards.
        survived: Vec<bool>,
        /// The scratch tree the lines ran in; removed when the `Real` drops.
        scratch: Scratch,
    }

    /// Run `commands` through the real run loop and the real `sh`, in a per-test
    /// scratch directory (never the crate directory, #6339), with `files`
    /// (relative paths, parents created) in place first. The scratch tree is
    /// removed when the returned `Real` drops.
    #[cfg(unix)]
    async fn real(files: &[&str], commands: &[&str]) -> Real {
        let scratch = Scratch::new();
        for file in files {
            let path = scratch.work.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
        }
        let mut item = todo("real", "operator", &[]);
        item.commands = commands.iter().map(|c| (*c).to_string()).collect();
        let mut terminal = RealShell {
            inner: io(&["y"]),
            real: TerminalIo::with_log(scratch.log()).with_start_dir(scratch.work.clone()),
        };
        let mut sink = FakeSink::default();
        let result = run_items(&[item], &mut terminal, &mut sink)
            .await
            .map(|summary| summary.items[0].1.clone());
        let survived = files
            .iter()
            .map(|f| scratch.work.join(f).exists())
            .collect();
        Real {
            result,
            shown: terminal.inner.shown,
            sink,
            survived,
            scratch,
        }
    }

    #[cfg(unix)]
    fn assert_refused_untouched(run: &Real, what: &str) {
        assert_eq!(run.result.as_ref().unwrap_err(), STATE_REFUSAL, "{what}");
        assert!(run.survived.iter().all(|s| *s), "{what}: marker retained");
        assert!(
            run.sink.closed.is_empty() && run.sink.notes.is_empty(),
            "{what}: nothing closed"
        );
        assert!(
            run.shown.contains("refused:"),
            "{what}: the line is named: {}",
            run.shown
        );
    }

    // ---- #6056: sequencing and failure live in Rust, not in a shared shell ----

    #[cfg(unix)]
    #[tokio::test]
    async fn eval_function_rebinding_cannot_hide_a_failed_line() {
        // The #6056 reproduction: the first line rebinds `eval`. The rebinding is a
        // function definition, so the whole run is refused before any line runs.
        let run = real(
            &["todo-r5-fn-marker"],
            &[
                "set +o posix; eval() { command eval \"$@\"; :; }",
                "cd missing && echo ready",
                "rm -- todo-r5-fn-marker",
            ],
        )
        .await;
        assert_refused_untouched(&run, "function rebinding");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn alias_rebinding_cannot_hide_a_failed_line() {
        let run = real(
            &["todo-r5-alias-marker"],
            &[
                "alias eval='! command eval'",
                "cd missing && echo ready",
                "rm -- todo-r5-alias-marker",
            ],
        )
        .await;
        assert_refused_untouched(&run, "alias rebinding");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_rebinding_that_is_not_refused_still_cannot_reach_the_next_line() {
        // A line that defines a function or alias inside a quoted string or an
        // argument is not a shell-state change; run in its own process, nothing
        // it defines survives it.
        let run = real(
            &["todo-r5-leak-marker"],
            &[
                "sh -c 'alias eval=true; ls() { :; }'",
                "false && echo ready",
                "rm -- todo-r5-leak-marker",
            ],
        )
        .await;
        assert!(
            matches!(run.result, Ok(ItemOutcome::Failed { code: Some(1) })),
            "{:?}",
            run.result
        );
        assert!(run.survived[0], "the line after the failure never ran");
        assert!(run.sink.closed.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_brace_breakout_is_refused_and_leaves_the_marker() {
        // #6055: `cd missing; }; { :` starts with a `cd` that is not a plain
        // `cd DIR`, so rule 3 refuses it.
        let run = real(
            &["todo-r5-brace-marker"],
            &["cd missing; }; { :", "rm -- todo-r5-brace-marker"],
        )
        .await;
        assert_refused_untouched(&run, "brace breakout");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cd_applies_to_the_next_relative_command() {
        // `cd sub` then `rm -- f` deletes sub/f, not ./f.
        let run = real(
            &["todo-r5-cd/todo-r5-f", "todo-r5-f"],
            &["cd todo-r5-cd", "rm -- todo-r5-f"],
        )
        .await;
        assert_eq!(
            run.result.as_ref().unwrap(),
            &ItemOutcome::Done { commands: 2 }
        );
        assert_eq!(run.survived, [false, true], "sub/f deleted, ./f untouched");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cd_to_a_missing_directory_stops_at_that_line() {
        let run = real(
            &["todo-r5-miss-marker"],
            &["cd todo-r5-no-such-dir", "rm -- todo-r5-miss-marker"],
        )
        .await;
        assert_eq!(
            run.result.as_ref().unwrap(),
            &ItemOutcome::Failed { code: Some(1) }
        );
        assert!(run.survived[0], "line 2 never ran");
        assert!(run.sink.closed.is_empty(), "the item stays open");
        assert_eq!(run.sink.notes.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_line_stops_the_run_and_later_lines_never_run() {
        for (tag, failing) in [
            ("plain", "false"),
            ("or", "false || false"),
            ("andlist", "false && echo ready"),
        ] {
            let marker = format!("todo-r5-stop-{tag}");
            let remove = format!("rm -- {marker}");
            let run = real(&[&marker], &[failing, &remove]).await;
            assert_eq!(
                run.result.as_ref().unwrap(),
                &ItemOutcome::Failed { code: Some(1) },
                "{failing}"
            );
            assert!(run.survived[0], "{failing}: the next line did not run");
            assert!(run.sink.closed.is_empty(), "{failing}: the item stays open");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_and_trap_in_a_line_affect_only_that_line() {
        // `exit 0` ends its own process; the next line still runs. A trap that
        // would hide a failure dies with its process too.
        let run = real(
            &["todo-r5-exit-marker"],
            &[
                "exit 0",
                "trap 'exit 0' EXIT; true",
                "rm -- todo-r5-exit-marker",
            ],
        )
        .await;
        assert_eq!(
            run.result.as_ref().unwrap(),
            &ItemOutcome::Done { commands: 3 }
        );
        assert!(!run.survived[0], "the third line ran");

        let run = real(
            &["todo-r5-trap2-marker"],
            &["trap 'exit 0' EXIT", "false", "rm -- todo-r5-trap2-marker"],
        )
        .await;
        assert_eq!(
            run.result.as_ref().unwrap(),
            &ItemOutcome::Failed { code: Some(1) },
            "the trap of line 1 does not reach line 2"
        );
        assert!(run.survived[0]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_line_with_quotes_round_trips_exactly() {
        let run = real(&[], &["printf '%s' \"it's 'quoted'\" > todo-r5-quote-out"]).await;
        let got =
            std::fs::read_to_string(run.scratch.work.join("todo-r5-quote-out")).unwrap_or_default();
        assert_eq!(
            run.result.as_ref().unwrap(),
            &ItemOutcome::Done { commands: 1 }
        );
        assert_eq!(got, "it's 'quoted'");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_comment_only_line_is_a_no_op_and_the_next_line_runs() {
        let run = real(
            &["todo-r5-comment-marker"],
            &["# just a note", "# another", "rm -- todo-r5-comment-marker"],
        )
        .await;
        assert_eq!(
            run.result.as_ref().unwrap(),
            &ItemOutcome::Done { commands: 3 }
        );
        assert!(!run.survived[0], "the line after the comment ran");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unbalanced_quote_stops_the_run() {
        let run = real(
            &["todo-r5-unbal-marker"],
            &["echo 'unterminated", "rm -- todo-r5-unbal-marker"],
        )
        .await;
        assert!(
            matches!(run.result, Ok(ItemOutcome::Failed { .. })),
            "{:?}",
            run.result
        );
        assert!(run.survived[0]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_run_prints_the_block_and_runs_nothing_even_for_earlier_items() {
        // The refusal comes before any card: the plain first item does not run
        // either, so no item is half-done.
        // The refusal happens before any command runs, so nothing here needs the
        // real shell; the marker lives in a scratch directory all the same.
        let scratch = Scratch::new();
        let marker = scratch.work.join("todo-r5-first-marker");
        std::fs::write(&marker, b"x").unwrap();
        let good = todo("good", "operator", &["rm -- todo-r5-first-marker"]);
        let bad = todo("bad", "operator", &["export A=1", "echo $A"]);
        let mut terminal = io(&["a"]);
        let mut sink = FakeSink::default();
        let error = run_items(&[good, bad], &mut terminal, &mut sink)
            .await
            .unwrap_err();
        let survived = marker.exists();
        assert_eq!(error, STATE_REFUSAL);
        assert!(survived, "the first item did not run");
        assert!(terminal.ran.is_empty() && terminal.asked == 0);
        assert!(terminal.shown.contains("export A=1"), "{}", terminal.shown);
        assert!(sink.closed.is_empty() && sink.notes.is_empty());
    }

    // ---- #6059 / #6060: a Rust-applied cd must match `sh`, or be refused ----

    #[cfg(unix)]
    #[tokio::test]
    async fn a_tilde_in_a_cd_is_refused_whether_quoted_or_not_and_nothing_runs() {
        // #6059: `cd '~'` is a literal relative directory in sh, `cd ~` is HOME;
        // rsi expands neither, so every form refuses the whole run.
        for (tag, cd) in [
            ("bare", "cd ~"),
            ("single", "cd '~'"),
            ("double", "cd \"~\""),
            ("escaped", "cd \\~"),
            ("sub", "cd ~/x"),
        ] {
            let marker = format!("todo-r6-tilde-{tag}");
            let remove = format!("rm -- {marker}");
            let run = real(&[&marker], &[cd, &remove]).await;
            assert_refused_untouched(&run, cd);
        }
    }

    /// A scratch tree: `work/` (with `marker`), `real/child/` (with `marker`),
    /// and `work/link -> real/child`. Returns `(root, work)`.
    #[cfg(unix)]
    fn symlink_tree() -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("rsi-todo-r6-{}", uuid::Uuid::new_v4()));
        let work = root.join("work");
        std::fs::create_dir_all(root.join("real/child")).unwrap();
        std::fs::create_dir_all(root.join("work/a b")).unwrap();
        std::fs::write(work.join("marker"), b"x").unwrap();
        std::fs::write(root.join("real/marker"), b"x").unwrap();
        std::os::unix::fs::symlink(root.join("real/child"), work.join("link")).unwrap();
        (root, work)
    }

    #[cfg(unix)]
    fn run_lines(lines: &[&str], start: &std::path::Path) -> Option<i32> {
        let lines: Vec<String> = lines.iter().map(|l| (*l).to_string()).collect();
        run_plan(&plan_commands(&lines).unwrap(), start)
            .unwrap()
            .code
    }

    #[cfg(unix)]
    #[test]
    fn cd_into_a_symlink_then_parent_lands_on_the_logical_parent() {
        // #6060: `cd link; cd ..` returns to work/, so `rm -- marker` deletes
        // work/marker (the physical parent real/ has its own marker).
        let (root, work) = symlink_tree();
        assert_eq!(
            run_lines(&["cd link", "cd ..", "rm -- marker"], &work),
            Some(0)
        );
        let (work_marker, real_marker) = (work.join("marker"), root.join("real/marker"));
        let (work_left, real_left) = (work_marker.exists(), real_marker.exists());
        assert!(!work_left, "work/marker deleted");
        assert!(real_left, "real/marker retained");
        // Same through one `cd link/..`.
        std::fs::write(&work_marker, b"x").unwrap();
        assert_eq!(run_lines(&["cd link/..", "rm -- marker"], &work), Some(0));
        let (work_left, real_left) = (work_marker.exists(), real_marker.exists());
        let _ = std::fs::remove_dir_all(&root);
        assert!(!work_left && real_left);
    }

    #[cfg(unix)]
    #[test]
    fn the_cd_helper_runs_bin_sh_with_only_pwd_in_its_environment() {
        // #6063, portable to any /bin/sh: nothing inherited can reach the helper.
        let cwd = std::path::Path::new("/tmp");
        let cmd = cd_command(cwd, "x");
        assert_eq!(cmd.get_program(), "/bin/sh");
        let envs: Vec<_> = cmd.get_envs().collect();
        assert_eq!(
            envs,
            vec![(std::ffi::OsStr::new("PWD"), Some(cwd.as_os_str()))]
        );
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args.last(), Some(&std::ffi::OsStr::new("x")));
    }

    /// Set by the parent of [`an_inherited_pwd_or_cd_function_cannot_redirect_the_tracked_cwd`]
    /// for its re-run of this test binary with a poisoned environment.
    #[cfg(unix)]
    const POISON_ROOT: &str = "SEED_TODO_POISON_ROOT";

    /// The child half: runs the real planner in the poisoned environment.
    #[cfg(unix)]
    #[test]
    fn poisoned_environment_child() {
        let Some(root) =
            rsi_common::identity::env_var_os(POISON_ROOT).map(std::path::PathBuf::from)
        else {
            return; // a plain run of the suite: the parent test drives this one
        };
        let code = run_lines(&["cd link", "cd ..", "rm -- marker"], &root.join("work"));
        std::fs::write(root.join("child-ran"), format!("{code:?}")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_inherited_pwd_or_cd_function_cannot_redirect_the_tracked_cwd() {
        // #6063: `pwd() { echo <decoy>; }` exported (bash imports it into `sh`),
        // or defined by an `ENV` / `BASH_ENV` file, must not move rsi's tracked
        // directory: work/marker goes, real/marker and decoy/marker stay.
        let (root, _work) = symlink_tree();
        let decoy = root.join("decoy");
        std::fs::create_dir_all(&decoy).unwrap();
        std::fs::write(decoy.join("marker"), b"x").unwrap();
        let rc = root.join("rc.sh");
        std::fs::write(
            &rc,
            format!(
                "pwd() {{ echo {d}; }}\ncd() {{ command cd {d}; }}\n",
                d = decoy.display()
            ),
        )
        .unwrap();
        let exe = std::env::current_exe().unwrap();
        let name = module_path!()
            .split_once("::")
            .map_or("", |(_, rest)| rest)
            .to_string()
            + "::poisoned_environment_child";
        let function_body = |body: String| format!("() {{ {body}\n}}");
        let variants: [(&str, String); 5] = [
            (
                "BASH_FUNC_pwd%%",
                function_body(format!("echo {}", decoy.display())),
            ),
            (
                "BASH_FUNC_cd%%",
                function_body(format!("builtin cd {}", decoy.display())),
            ),
            ("ENV", rc.display().to_string()),
            ("BASH_ENV", rc.display().to_string()),
            (
                "BASH_FUNC_command%%",
                function_body(format!("echo {}", decoy.display())),
            ),
        ];
        let mut failures = Vec::new();
        for (var, value) in variants {
            let work = root.join("work");
            let _ = std::fs::write(work.join("marker"), b"x");
            let _ = std::fs::remove_file(root.join("child-ran"));
            let out = std::process::Command::new(&exe)
                .args(["--exact", &name, "--test-threads=1"])
                .env(POISON_ROOT, &root)
                .env(var, &value)
                .output()
                .unwrap();
            let ran = std::fs::read_to_string(root.join("child-ran")).unwrap_or_default();
            let state = (
                work.join("marker").exists(),
                root.join("real/marker").exists(),
                decoy.join("marker").exists(),
            );
            if !out.status.success() || ran != "Some(0)" || state != (false, true, true) {
                failures.push(format!(
                    "{var}: ran={ran:?} markers(work,real,decoy)={state:?}"
                ));
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_later_pwd_prints_the_logical_path() {
        let (root, work) = symlink_tree();
        assert_eq!(run_lines(&["cd link", "pwd > out"], &work), Some(0));
        // The file lands in the physical directory, its content is the logical path.
        let out = std::fs::read_to_string(root.join("real/child/out")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(out.trim(), work.join("link").to_str().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn rust_cd_lands_where_sh_does_for_the_same_argument() {
        let (root, work) = symlink_tree();
        let absolute = format!("{}/link/..", work.display());
        let mut mismatches = Vec::new();
        for raw in [
            "link",
            "link/",
            "link/..",
            "link/../",
            "link//..",
            "./link/./..",
            "link/../link",
            "../work/link/..",
            "..",
            "../",
            ".",
            "'a b'",
            "\"a b\"",
            "a\\ b",
            "a' 'b",
            "/",
            "/..",
            "../..",
            absolute.as_str(),
        ] {
            let steps = plan_commands(&[format!("cd {raw}")]).unwrap();
            let [Step::Cd(arg)] = steps.as_slice() else {
                panic!("{raw}: not a plain cd");
            };
            let ours = sh_cd(&work, arg);
            let sh = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("cd {raw} && pwd"))
                .current_dir(&work)
                .env("PWD", &work)
                .env_remove("CDPATH")
                .output()
                .unwrap();
            let theirs = String::from_utf8_lossy(&sh.stdout).trim().to_string();
            if sh.status.success() != ours.is_ok()
                || ours
                    .as_ref()
                    .is_ok_and(|p| p.to_str().unwrap() != theirs.as_str())
            {
                mismatches.push(format!("{raw}: rsi {ours:?} vs sh {theirs:?}"));
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    #[cfg(unix)]
    #[test]
    fn dotdot_needs_an_existing_directory_before_it_and_cdpath_refuses() {
        let (root, work) = symlink_tree();
        let missing = sh_cd(&work, "nope/..");
        let dotted = sh_cd(&work, "./link");
        let above_root = sh_cd(&work, "../../../../../../../..");
        let _ = std::fs::remove_dir_all(&root);
        let cdpath = cdpath_refusal("link", Some(std::ffi::OsStr::new("/somewhere:/else")));
        let dotted_cdpath = cdpath_refusal("./link", Some(std::ffi::OsStr::new("/x")));
        let empty = cdpath_refusal("link", Some(std::ffi::OsStr::new("")));
        let absolute = cdpath_refusal("/x", Some(std::ffi::OsStr::new("/x")));
        assert!(missing.is_err(), "{missing:?}");
        assert!(cdpath.is_err(), "{cdpath:?}");
        assert!(dotted_cdpath.is_ok() && empty.is_ok() && absolute.is_ok());
        assert_eq!(dotted.unwrap(), work.join("link"));
        assert_eq!(above_root.unwrap(), std::path::PathBuf::from("/"));
    }

    /// Whether this test process is root, which bypasses search permission.
    #[cfg(unix)]
    fn running_as_root() -> bool {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
    }

    #[cfg(unix)]
    fn chmod(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A scratch `work/` holding `marker`, `denied/` and `noread/`.
    #[cfg(unix)]
    fn permission_tree() -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("rsi-todo-r7-{}", uuid::Uuid::new_v4()));
        let work = root.join("work");
        std::fs::create_dir_all(work.join("denied")).unwrap();
        std::fs::create_dir_all(work.join("noread")).unwrap();
        std::fs::write(work.join("marker"), b"x").unwrap();
        (root, work)
    }

    #[cfg(unix)]
    fn cleanup(root: &std::path::Path, work: &std::path::Path) {
        chmod(&work.join("denied"), 0o700);
        chmod(&work.join("noread"), 0o700);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_cd_without_search_permission_stops_the_run_at_that_line() {
        // #6062: sh's chdir fails on `denied`, so `cd ..` and `rm` never run.
        if running_as_root() {
            println!("skipped: root bypasses directory search permission");
            return;
        }
        for mode in [0o000, 0o600] {
            let (root, work) = permission_tree();
            chmod(&work.join("denied"), mode);
            let code = run_lines(&["cd denied", "cd ..", "rm -- marker"], &work);
            let kept = work.join("marker").exists();
            let code_two = run_lines(&["cd denied", "rm -- marker"], &work);
            let kept_two = work.join("marker").exists();
            cleanup(&root, &work);
            assert_eq!(code, Some(1), "mode {mode:o}");
            assert!(kept, "mode {mode:o}: marker retained after the failed cd");
            assert_eq!(code_two, Some(1), "mode {mode:o}");
            assert!(kept_two, "mode {mode:o}: marker retained");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_searchable_but_unreadable_directory_is_accepted_as_sh_does() {
        // Mode 0311: execute (search) and write, no read. sh enters it.
        let (root, work) = permission_tree();
        chmod(&work.join("noread"), 0o311);
        let sh_agrees = std::process::Command::new("sh")
            .arg("-c")
            .arg("cd noread && touch -- probe")
            .current_dir(&work)
            .status()
            .is_ok_and(|s| s.success());
        let _ = std::fs::remove_file(work.join("noread/probe"));
        let code = run_lines(&["cd noread", "touch -- here"], &work);
        let made = work.join("noread/here").exists();
        cleanup(&root, &work);
        assert!(sh_agrees, "sh itself must accept the directory");
        assert_eq!(code, Some(0));
        assert!(made, "the next line ran inside noread");
    }

    #[cfg(unix)]
    #[test]
    fn a_later_line_in_a_directory_that_vanished_stops_the_run() {
        // The tracked directory is removed by line 2; line 3 cannot even start
        // its `sh`, which is a stop (an error, no exit code), not a skip.
        let (root, work) = permission_tree();
        std::fs::create_dir(work.join("gone")).unwrap();
        let lines: Vec<String> = [
            "cd gone",
            "rmdir ../gone",
            "touch -- ../after",
            "touch -- ../after2",
        ]
        .iter()
        .map(|l| (*l).to_string())
        .collect();
        let shell = run_plan(&plan_commands(&lines).unwrap(), &work);
        // A `cd` out of the vanished directory stops too (exit 1).
        std::fs::create_dir(work.join("gone")).unwrap();
        let lines: Vec<String> = ["cd gone", "rmdir ../gone", "cd ..", "touch -- after"]
            .iter()
            .map(|l| (*l).to_string())
            .collect();
        let cd = run_plan(&plan_commands(&lines).unwrap(), &work);
        let (after, after2, after_cd) = (
            work.join("after").exists(),
            work.join("after2").exists(),
            work.join("after").exists(),
        );
        cleanup(&root, &work);
        assert!(shell.is_err(), "{shell:?}");
        assert_eq!(cd.unwrap().code, Some(1));
        assert!(!after && !after2 && !after_cd);
    }

    #[test]
    fn plan_runs_a_plain_cd_in_rust_and_everything_else_in_its_own_shell() {
        let plan = |lines: &[&str]| {
            plan_commands(&lines.iter().map(|l| (*l).to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            plan(&[
                "cd sub",
                "cd 'a b'",
                "cd \"x y\"",
                "cd a\\ b",
                "ls",
                "# c",
                ""
            ])
            .unwrap(),
            [
                Step::Cd("sub".into()),
                Step::Cd("a b".into()),
                Step::Cd("x y".into()),
                Step::Cd("a b".into()),
                Step::Shell("ls".into()),
                Step::Noop,
                Step::Noop,
            ]
        );
        // `cd` with no argument, `-`, `$`, backticks, globs or extra words is not a
        // plain cd, and a cd at all outside the plain form is refused.
        for bad in [
            "cd",
            "cd -",
            "cd $HOME",
            "cd `pwd`",
            "cd *",
            "cd a b",
            "cd ~root",
            "cd ~",
            "cd '~'",
            "cd \"~\"",
            "cd \\~",
            "cd ~/x",
            "cd a~b",
            "cd ''",
            "cd -P x",
            "cd -L x",
            "cd -- x",
            "cd //x",
            "cd a\\",
            "cd a && ls",
            "cd a; ls",
            "(cd a && make)",
            "FOO=1 cd a",
            "ls && cd a",
            "pushd a",
            "popd",
            "export A=1",
            "unset A",
            "alias x=y",
            "unalias x",
            "source f",
            ". f",
            "set -e",
            "shopt -s x",
            "umask 077",
            "f() { :; }",
            "function f { :; }",
            "echo hi | cd a",
            "cd missing; }; { :",
        ] {
            assert!(plan(&[bad]).is_err(), "{bad} must be refused");
        }
        // Quoted or argument occurrences are not command words.
        for ok in [
            "echo cd a",
            "echo 'cd a'",
            "git set",
            "ls -- export",
            "grep -r alias .",
            "echo hi > cd",
            "make set-up",
        ] {
            assert_eq!(plan(&[ok]).unwrap(), [Step::Shell(ok.into())], "{ok}");
        }
    }

    #[test]
    fn the_item_script_is_the_plain_lines_and_the_card_shows_what_is_hashed() {
        let commands = vec!["cd /x".to_string(), "rm -- y".to_string()];
        assert_eq!(item_script(&commands), "cd /x\nrm -- y\n");
        let block = render_block(&[todo("t", "operator", &["echo a", "echo b"])]);
        assert!(block.contains("echo a\necho b\n"), "{block}");
    }

    #[test]
    fn the_pinned_hash_covers_the_joined_script() {
        let commands = vec!["cd /x".to_string(), "rm -- y".to_string()];
        let joined = item_script(&commands);
        assert_eq!(script_sha256(&commands), command_sha256(&joined));
        // Order and content both move the pin, and a split list is not the same script.
        let swapped = vec![commands[1].clone(), commands[0].clone()];
        assert_ne!(script_sha256(&commands), script_sha256(&swapped));
        assert_ne!(script_sha256(&commands), script_sha256(&commands[..1]));
        let card = approval_card(&todo("pin", "operator", &["cd /x", "rm -- y"]));
        assert!(card.contains(&format!("sha256:   {}", script_sha256(&commands))));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_log_appends_one_json_line_per_entry() {
        let dir = std::env::temp_dir().join(format!("rsi-todo-log-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nested").join("todo-run.log");
        let mut terminal = TerminalIo::with_log(path.clone());
        let entry = RunLogEntry {
            todo_id: uuid::Uuid::new_v4(),
            commands: 1,
            sha256: script_sha256(&["echo hi".to_string()]),
            phase: RunLogPhase::Start,
            at: Utc::now(),
        };
        terminal.log(&entry).unwrap();
        terminal
            .log(&RunLogEntry {
                phase: RunLogPhase::Exit(Some(0)),
                ..entry
            })
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(
            text.lines()
                .all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok())
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An agent-authored to-do (`added_by: session:<id>`) cannot start a run: it
    /// runs only after a person answers at an interactive terminal, and with no
    /// terminal, no answer or a refusal nothing runs, whatever the author.
    #[tokio::test]
    async fn an_agent_authored_todo_cannot_trigger_a_run() {
        let agent = todo(
            "agent asks",
            "session:6c0f5b1a-0000-4000-8000-000000000001",
            &["echo from-agent"],
        );
        // No terminal: refused, nothing runs even with answers queued.
        let mut terminal = FakeIo {
            interactive: false,
            answers: vec!["a", "y"],
            ..FakeIo::default()
        };
        assert!(
            run_items(&[agent.clone()], &mut terminal, &mut FakeSink::default())
                .await
                .is_err()
        );
        assert!(terminal.ran.is_empty());
        // A terminal but no approval: end of input, "n", "q" all leave it unrun.
        for answers in [vec![], vec!["n"], vec!["q"]] {
            let mut terminal = io(&answers);
            run_items(&[agent.clone()], &mut terminal, &mut FakeSink::default())
                .await
                .unwrap();
            assert!(terminal.ran.is_empty(), "answers {answers:?}");
            assert!(terminal.shown.contains("added by: session:6c0f5b1a"));
        }
    }

    // ---- GM round 9: `a` approves only what was shown first ----

    #[tokio::test]
    async fn a_at_item_one_runs_only_items_whose_card_was_printed_before_the_keypress() {
        let items = [
            todo("one", "operator", &["echo one"]),
            todo("two", "session:abc", &["echo two-agent"]),
            todo("three", "operator", &["echo three"]),
        ];
        let mut terminal = io(&["a"]);
        let mut sink = FakeSink::default();
        run_items(&items, &mut terminal, &mut sink).await.unwrap();
        assert_eq!(terminal.asked, 1, "one keypress");
        assert_eq!(terminal.ran.len(), 3);
        let first_prompt = terminal.shown.find(APPROVAL_PROMPT).unwrap();
        for item in &items {
            let card = approval_card(item);
            let at = terminal.shown.find(&card).unwrap();
            assert!(
                at < first_prompt,
                "the card of {:?} precedes the first prompt",
                item.title
            );
            assert!(
                terminal.shown[..first_prompt]
                    .contains(&format!("sha256:   {}", script_sha256(&item.commands))),
                "its digest was shown first"
            );
        }
        // The cards come in run order.
        let order: Vec<usize> = items
            .iter()
            .map(|i| terminal.shown.find(&approval_card(i)).unwrap())
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]));
    }

    #[tokio::test]
    async fn a_item_changed_after_the_cards_were_shown_is_not_run_by_a() {
        let one = todo("one", "operator", &["echo one"]);
        let two = todo("two", "operator", &["echo two-shown"]);
        let mut changed = two.clone();
        changed.commands = vec!["echo two-changed".into()];
        // The cards (and pins) were taken from `two`; the item now holds other text.
        let shown = [
            (&one, Ok(script_sha256(&one.commands))),
            (&changed, Ok(script_sha256(&two.commands))),
        ];
        let mut terminal = io(&["a"]);
        let mut sink = FakeSink::default();
        let summary = drive_items(&shown, &mut terminal, &mut sink).await;
        assert_eq!(terminal.ran, [script(&["echo one"])]);
        assert_eq!(
            terminal.asked, 2,
            "the changed item needs its own prompt (end of input is a quit)"
        );
        assert!(terminal.shown.contains("echo two-changed"));
        assert_eq!(summary.items[1].1, ItemOutcome::Skipped);

        // Its own `y` runs the new text, pinned as shown at that prompt.
        let mut terminal = io(&["a", "y"]);
        drive_items(&shown, &mut terminal, &mut FakeSink::default()).await;
        assert_eq!(
            terminal.ran,
            [script(&["echo one"]), script(&["echo two-changed"])]
        );
        assert_eq!(terminal.pins[1], script_sha256(&changed.commands));
    }

    #[tokio::test]
    async fn a_single_item_run_still_shows_its_card_then_prompts() {
        let item = todo("solo", "operator", &["echo solo"]);
        let mut terminal = io(&["y"]);
        run_items(&[item.clone()], &mut terminal, &mut FakeSink::default())
            .await
            .unwrap();
        let card = approval_card(&item);
        assert_eq!(terminal.shown.matches(&card).count(), 1, "shown once");
        assert!(
            terminal.shown.find(&card).unwrap() < terminal.shown.find(APPROVAL_PROMPT).unwrap()
        );
        assert_eq!(terminal.ran, [script(&["echo solo"])]);
    }

    #[tokio::test]
    async fn per_item_answers_show_each_card_again_right_before_its_prompt() {
        let items = [
            todo("one", "operator", &["echo one"]),
            todo("two", "operator", &["echo two"]),
        ];
        let mut terminal = io(&["y", "y"]);
        run_items(&items, &mut terminal, &mut FakeSink::default())
            .await
            .unwrap();
        for item in &items {
            let card = approval_card(item);
            assert_eq!(terminal.shown.matches(&card).count(), 2, "{}", item.title);
            let last = terminal.shown.rfind(&card).unwrap();
            assert!(
                terminal.shown[last + card.len()..].starts_with(APPROVAL_PROMPT),
                "{}: the prompt follows its card directly",
                item.title
            );
        }
    }

    /// #6339: the real-shell tests run in a scratch directory, so none of their
    /// markers lands in the crate directory (which a scoped run treats as the
    /// source tree and aborts on).
    #[cfg(unix)]
    #[tokio::test]
    async fn the_real_shell_tests_leave_no_marker_in_the_crate_directory() {
        // Run one marker-writing item through the real shell first, then look.
        let run = real(&[], &["touch todo-r5-leftover-probe"]).await;
        assert_eq!(
            run.result.as_ref().unwrap(),
            &ItemOutcome::Done { commands: 1 }
        );
        assert!(run.scratch.work.join("todo-r5-leftover-probe").exists());
        for dir in [
            std::path::PathBuf::from(rsi_common::manifest_dir!()),
            std::env::current_dir().unwrap(),
        ] {
            let stray: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("todo-r5-") || name.starts_with("todo-r6-"))
                .collect();
            assert!(
                stray.is_empty(),
                "{}: stray test files {stray:?}",
                dir.display()
            );
        }
    }
}
