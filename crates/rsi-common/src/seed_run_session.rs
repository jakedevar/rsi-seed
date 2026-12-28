//! #9681: Typed single-session CLI driver (`seed-rpc run-session`).
//!
//! Connects to a running `seedd` Unix socket using the operator key supplied on
//! standard input (`--operator-key-stdin`), validates all session parameters
//! with typed checks, launches one session, waits until it reaches a terminal
//! state or the time limit passes, prints one JSON object on stdout, and exits
//! with a distinct code for completed, failed, interrupted, and timed-out runs.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::identity;
use crate::rpc::RpcResponse;
use crate::seed_policy::SEED_POLICY_MODEL_MAX_BYTES;
use crate::session_profile::{self, SessionProfileId};
use crate::types::{ConversationEvent, SessionProvider, SessionStatus};

/// Exit code when the session reached `Completed`.
pub const EXIT_COMPLETED: u8 = 0;
/// Exit code for CLI validation, configuration, or transport failures before launch.
pub const EXIT_ERROR: u8 = 1;
/// Exit code when the daemon refused an RPC call before launch (e.g. `LaunchSession`).
pub const EXIT_RPC_ERROR: u8 = 2;
/// Exit code when the session reached `Failed` (or unexpected `Archived`/`Deleted`).
pub const EXIT_FAILED: u8 = 10;
/// Exit code when the session reached `Interrupted` (including signal interruption).
pub const EXIT_INTERRUPTED: u8 = 11;
/// Exit code when the caller's time limit expired before the session finished.
pub const EXIT_TIMEOUT: u8 = 12;
/// Exit code when a socket or project path is refused by identity guards.
pub const EXIT_PATH_REFUSED: u8 = identity::HOME_REFUSAL_EXIT_CODE as u8;

/// Single source of truth for the default provider when neither CLI nor config specifies one.
pub const DEFAULT_PROVIDER: SessionProvider = SessionProvider::Claude;

/// Required confirmation string for `InterruptSessionNow` (see `seedd/src/lifecycle.rs`).
pub const INTERRUPT_NOW_CONFIRMATION: &str = "INTERRUPT NOW";

/// Data table of provider CLI executable names (primary first, aliases after).
/// Matches `rsid_leaf::provider_cli::missing_provider_clis`.
pub const PROVIDER_CLI_SPECS: &[(SessionProvider, &[&str])] = &[
    (SessionProvider::Claude, &["claude"]),
    (SessionProvider::Codex, &["codex"]),
    (SessionProvider::Pioneer, &["codex"]),
    (SessionProvider::OpenRouter, &["codex"]),
    (SessionProvider::Bedrock, &["codex"]),
    (SessionProvider::CodexAppServer, &["codex"]),
    (
        SessionProvider::Antigravity,
        &["agy", "antigravity", "antigravity-cli"],
    ),
    (SessionProvider::Local, &[]),
    (SessionProvider::Harness, &[]),
];

/// Additional third-party CLI names masked in offline stand-in mode alongside every
/// name declared in [`PROVIDER_CLI_SPECS`].
const EXTRA_STANDIN_MASK_CLIS: &[&str] = &["gemini", "opencode"];

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MIN_TIMEOUT_SECS: u64 = 1;
pub const MAX_TIMEOUT_SECS: u64 = 86_400;

/// `owner_stop_secs`, a bound of an own-daemon run.
///
/// It is how long `seedd` may take to exit once it has to stop, and how long past
/// the run's time limit it leaves this driver to interrupt and report before it
/// ends the run itself.
pub const DEFAULT_OWNER_STOP_SECS: u64 = 30;
pub const MIN_OWNER_STOP_SECS: u64 = 5;
pub const MAX_OWNER_STOP_SECS: u64 = 300;

/// `reconnect_secs`: how long a run without `--expect-daemon-pid` keeps trying
/// while nothing listens on the socket, as a restarting daemon needs.
pub const DEFAULT_RECONNECT_SECS: u64 = 60;
pub const MIN_RECONNECT_SECS: u64 = 1;
pub const MAX_RECONNECT_SECS: u64 = 3_600;

/// A pinned daemon cannot be replaced, so once nothing listens it is gone. The
/// wait only rides out a connect refused by a full accept queue (macOS).
const PINNED_DAEMON_GONE_AFTER: Duration = Duration::from_secs(2);

pub const DEFAULT_POLL_MS: u64 = 200;
pub const MIN_POLL_MS: u64 = 20;
pub const MAX_POLL_MS: u64 = 5_000;

pub const DEFAULT_TAG: &str = "cli";
pub const MAX_TAG_BYTES: usize = 64;
pub const MAX_EFFORT_BYTES: usize = 32;
pub const MAX_PROMPT_BYTES: usize = 1_048_576;
pub const MAX_CONFIG_BYTES: usize = 65_536;

const HEALTH_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const PROJECT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const LAUNCH_RPC_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_RPC_MAX_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_RPC_MIN_TIMEOUT: Duration = Duration::from_millis(500);
const INTERRUPT_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const INTERRUPT_RETRY_BUDGET: Duration = Duration::from_secs(10);
const INTERRUPT_RETRY_BACKOFF: Duration = Duration::from_millis(250);
const INTERRUPT_SETTLE_WAIT: Duration = Duration::from_secs(2);
const CONVERSATION_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const SLEEP_SLICE: Duration = Duration::from_millis(50);

pub const USAGE: &str = "\
usage: seed-rpc run-session --operator-key-stdin [--socket PATH]
           --project-dir DIR (--prompt TEXT | --prompt-file FILE)
           [--provider NAME] [--model MODEL] [--effort LEVEL] [--profile NAME]
           [--timeout SECONDS] [--poll-ms MS] [--tag TAG]
           [--expect-daemon-pid PID] [--config FILE]
       seed-rpc run-session --describe-provider [--config FILE] [--provider NAME] [--profile NAME]

Reads the 32-byte operator key from stdin (never argv or output), runs one
session to completion or timeout, prints one JSON object on stdout, and exits:
  0  Completed
  10 Failed
  11 Interrupted
  12 Time limit exceeded
  1  Invalid arguments, config, or transport error before launch; or the
     daemon went away before the session settled
  2  Daemon RPC refusal before launch
  78 Refused socket or project path";

/// Explicit status of `last_reply` so a missing, cut, or unreadable reply is never silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyStatus {
    /// A non-empty, non-offloaded assistant reply was read from the conversation.
    Present,
    /// The conversation was read, but contained no non-empty assistant reply.
    Missing,
    /// The assistant reply was offloaded or marked truncated.
    Truncated,
    /// `GetConversation` failed after the session settled; session state is still reported.
    Unavailable,
}

/// Optional JSON configuration file (`--config FILE`); unknown keys are refused.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSessionConfigFile {
    pub socket: Option<PathBuf>,
    pub project_dir: Option<PathBuf>,
    pub prompt: Option<String>,
    pub prompt_file: Option<PathBuf>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub profile: Option<String>,
    pub timeout_secs: Option<u64>,
    pub poll_ms: Option<u64>,
    pub tag: Option<String>,
    pub expect_daemon_pid: Option<u32>,
    pub owner_stop_secs: Option<u64>,
    pub reconnect_secs: Option<u64>,
}

/// Raw parsed CLI flags prior to merging with `--config` and typed validation.
#[derive(Debug, Default)]
struct CliFlags {
    help: bool,
    describe_provider: bool,
    operator_key_stdin: bool,
    config: Option<PathBuf>,
    socket: Option<PathBuf>,
    project_dir: Option<PathBuf>,
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    profile: Option<String>,
    timeout_secs: Option<u64>,
    poll_ms: Option<u64>,
    tag: Option<String>,
    expect_daemon_pid: Option<u32>,
}

/// Fully validated single-session request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedRunSession {
    pub socket: PathBuf,
    pub project_dir: PathBuf,
    pub prompt: String,
    pub provider: SessionProvider,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub profile: Option<SessionProfileId>,
    pub timeout: Duration,
    pub poll_interval: Duration,
    pub tag: String,
    pub expect_daemon_pid: Option<u32>,
    pub reconnect: Duration,
}

/// Single JSON object printed on stdout when a session has been launched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSessionOutput {
    pub session_id: Uuid,
    pub status: SessionStatus,
    pub reason: String,
    pub timed_out: bool,
    pub last_reply: Option<String>,
    pub reply_status: ReplyStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_detail: Option<String>,
    pub provider: SessionProvider,
    pub model: Option<String>,
    pub profile: SessionProfileId,
    pub stop_reason: Option<String>,
    pub num_turns: Option<u32>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub wall_time_ms: u64,
}

/// What `--describe-provider` prints: everything an own-daemon run needs to know
/// before it starts its daemon.
#[derive(Debug, Serialize)]
struct OwnRunDescription {
    #[serde(flatten)]
    provider: ProviderDescription,
    daemon_run_limit_secs: u64,
    daemon_stop_within_secs: u64,
}

/// Offline provider metadata emitted by `--describe-provider`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescription {
    pub provider: SessionProvider,
    pub primary_cli: Option<String>,
    pub cli_names: Vec<String>,
    pub mask_clis: Vec<String>,
}

/// Typed failure classifying the exit code cleanly.
#[derive(Debug)]
pub enum RunSessionError {
    Help,
    Usage(String),
    PathRefused(String),
    Rpc(String),
    Transport(String),
}

impl RunSessionError {
    fn exit_code(&self) -> u8 {
        match self {
            Self::Help => EXIT_COMPLETED,
            Self::Usage(_) | Self::Transport(_) => EXIT_ERROR,
            Self::PathRefused(_) => EXIT_PATH_REFUSED,
            Self::Rpc(_) => EXIT_RPC_ERROR,
        }
    }
}

/// Transport abstraction so unit tests exercise the entire driver offline.
pub trait RpcTransport {
    fn call(&mut self, method: &str, params: Value, timeout: Duration) -> std::io::Result<RpcResponse>;

    /// Whether anything accepts connections for the daemon.
    fn daemon_listening(&mut self) -> bool {
        true
    }
}

#[cfg(unix)]
struct UnixOperatorTransport {
    socket: PathBuf,
    key: crate::rpc::AgentTransportBearer,
}

#[cfg(unix)]
impl RpcTransport for UnixOperatorTransport {
    fn call(&mut self, method: &str, params: Value, timeout: Duration) -> std::io::Result<RpcResponse> {
        crate::agent_rpc_client::dispatch_with_operator_key(
            &self.socket,
            method,
            params,
            timeout,
            &self.key,
        )
    }

    /// One connect, nothing sent. Only "no socket" and "refused" say that
    /// nobody listens; any other failure is left to the calls to report.
    fn daemon_listening(&mut self) -> bool {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        !matches!(
            std::os::unix::net::UnixStream::connect(&self.socket),
            Err(err) if matches!(err.kind(), NotFound | ConnectionRefused)
        )
    }
}

#[cfg(unix)]
static SIGNAL_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_stop_signal(_sig: nix::libc::c_int) {
    SIGNAL_STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_stop_signal_handlers() {
    SIGNAL_STOP_REQUESTED.store(false, Ordering::SeqCst);
    let action = nix::sys::signal::SigAction::new(
        nix::sys::signal::SigHandler::Handler(handle_stop_signal),
        nix::sys::signal::SaFlags::empty(),
        nix::sys::signal::SigSet::empty(),
    );
    // SAFETY: `handle_stop_signal` performs only a single async-signal-safe atomic store.
    unsafe {
        let _ = nix::sys::signal::sigaction(nix::sys::signal::Signal::SIGTERM, &action);
        let _ = nix::sys::signal::sigaction(nix::sys::signal::Signal::SIGINT, &action);
        let _ = nix::sys::signal::sigaction(nix::sys::signal::Signal::SIGHUP, &action);
        let _ = nix::sys::signal::sigaction(nix::sys::signal::Signal::SIGQUIT, &action);
    }
}

/// Look up the declared CLI program names for `provider` from [`PROVIDER_CLI_SPECS`].
#[must_use]
pub fn provider_cli_names(provider: SessionProvider) -> &'static [&'static str] {
    PROVIDER_CLI_SPECS
        .iter()
        .find_map(|(p, names)| (*p == provider).then_some(*names))
        .unwrap_or(&[])
}

/// All unique CLI program names to mask in offline stand-in mode, derived from
/// [`PROVIDER_CLI_SPECS`] plus [`EXTRA_STANDIN_MASK_CLIS`].
#[must_use]
pub fn standin_mask_clis() -> Vec<String> {
    let mut seen = Vec::new();
    for (_, names) in PROVIDER_CLI_SPECS {
        for name in *names {
            if !seen.iter().any(|existing: &String| existing == name) {
                seen.push((*name).to_string());
            }
        }
    }
    for name in EXTRA_STANDIN_MASK_CLIS {
        if !seen.iter().any(|existing: &String| existing == name) {
            seen.push((*name).to_string());
        }
    }
    seen
}

/// Describe a resolved provider (primary CLI, alias CLIs, and stand-in mask list).
#[must_use]
pub fn describe_provider(provider: SessionProvider) -> ProviderDescription {
    let names = provider_cli_names(provider);
    ProviderDescription {
        provider,
        primary_cli: names.first().map(|s| (*s).to_string()),
        cli_names: names.iter().map(|s| (*s).to_string()).collect(),
        mask_clis: standin_mask_clis(),
    }
}

fn next_flag_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<String, RunSessionError> {
    let Some(value) = args.get(*index + 1) else {
        return Err(RunSessionError::Usage(format!("{flag} requires a value")));
    };
    *index += 2;
    Ok(value.clone())
}

fn parse_u64_flag(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<u64, RunSessionError> {
    let raw = next_flag_value(args, index, flag)?;
    raw.parse::<u64>()
        .map_err(|_| RunSessionError::Usage(format!("{flag} must be a positive integer, got `{raw}`")))
}

fn parse_u32_flag(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<u32, RunSessionError> {
    let raw = next_flag_value(args, index, flag)?;
    raw.parse::<u32>()
        .map_err(|_| RunSessionError::Usage(format!("{flag} must be a positive integer, got `{raw}`")))
}

fn parse_cli_flags(args: &[String]) -> Result<CliFlags, RunSessionError> {
    let mut flags = CliFlags::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                flags.help = true;
                i += 1;
            }
            "--describe-provider" => {
                flags.describe_provider = true;
                i += 1;
            }
            "--operator-key-stdin" => {
                flags.operator_key_stdin = true;
                i += 1;
            }
            "--config" => {
                flags.config = Some(PathBuf::from(next_flag_value(args, &mut i, "--config")?));
            }
            "--socket" => {
                flags.socket = Some(PathBuf::from(next_flag_value(args, &mut i, "--socket")?));
            }
            "--project-dir" => {
                flags.project_dir = Some(PathBuf::from(next_flag_value(
                    args,
                    &mut i,
                    "--project-dir",
                )?));
            }
            "--prompt" => {
                flags.prompt = Some(next_flag_value(args, &mut i, "--prompt")?);
            }
            "--prompt-file" => {
                flags.prompt_file = Some(PathBuf::from(next_flag_value(
                    args,
                    &mut i,
                    "--prompt-file",
                )?));
            }
            "--provider" => {
                flags.provider = Some(next_flag_value(args, &mut i, "--provider")?);
            }
            "--model" => {
                flags.model = Some(next_flag_value(args, &mut i, "--model")?);
            }
            "--effort" => {
                flags.effort = Some(next_flag_value(args, &mut i, "--effort")?);
            }
            "--profile" => {
                flags.profile = Some(next_flag_value(args, &mut i, "--profile")?);
            }
            "--timeout" => {
                flags.timeout_secs = Some(parse_u64_flag(args, &mut i, "--timeout")?);
            }
            "--poll-ms" => {
                flags.poll_ms = Some(parse_u64_flag(args, &mut i, "--poll-ms")?);
            }
            "--tag" => {
                flags.tag = Some(next_flag_value(args, &mut i, "--tag")?);
            }
            "--expect-daemon-pid" => {
                flags.expect_daemon_pid = Some(parse_u32_flag(args, &mut i, "--expect-daemon-pid")?);
            }
            other => {
                return Err(RunSessionError::Usage(format!("unknown argument `{other}`")));
            }
        }
    }
    Ok(flags)
}

fn read_bounded_utf8(path: &Path, max_bytes: usize, label: &str) -> Result<String, RunSessionError> {
    let file = std::fs::File::open(path)
        .map_err(|err| RunSessionError::Usage(format!("failed to open {label} `{}`: {err}", path.display())))?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| RunSessionError::Usage(format!("failed to read {label} `{}`: {err}", path.display())))?;
    if buf.len() > max_bytes {
        return Err(RunSessionError::Usage(format!(
            "{label} `{}` exceeds maximum size of {max_bytes} bytes",
            path.display()
        )));
    }
    String::from_utf8(buf)
        .map_err(|_| RunSessionError::Usage(format!("{label} `{}` is not valid UTF-8", path.display())))
}

fn load_config_file(path: &Path) -> Result<RunSessionConfigFile, RunSessionError> {
    let text = read_bounded_utf8(path, MAX_CONFIG_BYTES, "config file")?;
    let config = serde_json::from_str::<RunSessionConfigFile>(&text).map_err(|err| {
        RunSessionError::Usage(format!("invalid config file `{}`: {err}", path.display()))
    })?;
    if let Some(secs) = config.owner_stop_secs
        && !(MIN_OWNER_STOP_SECS..=MAX_OWNER_STOP_SECS).contains(&secs)
    {
        return Err(RunSessionError::Usage(format!(
            "`owner_stop_secs` must be between {MIN_OWNER_STOP_SECS} and {MAX_OWNER_STOP_SECS}"
        )));
    }
    if let Some(secs) = config.reconnect_secs
        && !(MIN_RECONNECT_SECS..=MAX_RECONNECT_SECS).contains(&secs)
    {
        return Err(RunSessionError::Usage(format!(
            "`reconnect_secs` must be between {MIN_RECONNECT_SECS} and {MAX_RECONNECT_SECS}"
        )));
    }
    Ok(config)
}

fn resolve_timeout_secs(raw: Option<u64>) -> Result<u64, RunSessionError> {
    let secs = raw.unwrap_or(DEFAULT_TIMEOUT_SECS);
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&secs) {
        return Err(RunSessionError::Usage(format!(
            "--timeout must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS} seconds"
        )));
    }
    Ok(secs)
}

fn resolve_provider(raw: Option<String>) -> Result<SessionProvider, RunSessionError> {
    match raw {
        Some(name) => SessionProvider::parse_name(&name).ok_or_else(|| {
            RunSessionError::Usage(format!(
                "unknown --provider `{name}`; accepted (case-insensitive): {}",
                SessionProvider::CANONICAL_NAMES.join(", ")
            ))
        }),
        None => Ok(DEFAULT_PROVIDER),
    }
}

fn validate_model(raw: &str) -> Result<String, RunSessionError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RunSessionError::Usage("--model must not be empty".into()));
    }
    if trimmed.len() > SEED_POLICY_MODEL_MAX_BYTES {
        return Err(RunSessionError::Usage(format!(
            "--model exceeds {SEED_POLICY_MODEL_MAX_BYTES} bytes"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err(RunSessionError::Usage(
            "--model must not contain whitespace or control characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_effort(raw: &str) -> Result<String, RunSessionError> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(RunSessionError::Usage("--effort must not be empty".into()));
    }
    if normalized.len() > MAX_EFFORT_BYTES {
        return Err(RunSessionError::Usage(format!(
            "--effort exceeds {MAX_EFFORT_BYTES} bytes"
        )));
    }
    let valid_chars = normalized.as_bytes()[0].is_ascii_alphabetic()
        && normalized
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !valid_chars {
        return Err(RunSessionError::Usage(format!(
            "invalid --effort `{raw}`: expected an ASCII identifier such as low, medium, high, xhigh or max"
        )));
    }
    Ok(normalized)
}

fn validate_tag(raw: &str) -> Result<String, RunSessionError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RunSessionError::Usage("--tag must not be empty".into()));
    }
    if trimmed.len() > MAX_TAG_BYTES {
        return Err(RunSessionError::Usage(format!(
            "--tag exceeds {MAX_TAG_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(RunSessionError::Usage(
            "--tag must not contain control characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_prompt(raw: String) -> Result<String, RunSessionError> {
    if raw.len() > MAX_PROMPT_BYTES {
        return Err(RunSessionError::Usage(format!(
            "prompt exceeds maximum size of {MAX_PROMPT_BYTES} bytes"
        )));
    }
    if raw.contains('\0') {
        return Err(RunSessionError::Usage(
            "prompt must not contain NUL bytes".into(),
        ));
    }
    if raw.trim().is_empty() {
        return Err(RunSessionError::Usage("prompt must not be empty".into()));
    }
    Ok(raw)
}

/// Parse and validate CLI flags (plus optional `--config` JSON file) into a
/// typed [`ValidatedRunSession`].
pub fn parse_and_validate(args: &[String]) -> Result<ValidatedRunSession, RunSessionError> {
    let flags = parse_cli_flags(args)?;
    validate_flags(flags)
}

fn validate_flags(flags: CliFlags) -> Result<ValidatedRunSession, RunSessionError> {
    if flags.help {
        return Err(RunSessionError::Help);
    }
    if !flags.operator_key_stdin {
        return Err(RunSessionError::Usage(
            "--operator-key-stdin is required (operator key must arrive on stdin, never argv)"
                .into(),
        ));
    }
    if flags.prompt.is_some() && flags.prompt_file.is_some() {
        return Err(RunSessionError::Usage(
            "--prompt and --prompt-file are mutually exclusive".into(),
        ));
    }

    let config = match &flags.config {
        Some(path) => load_config_file(path)?,
        None => RunSessionConfigFile::default(),
    };
    if config.prompt.is_some() && config.prompt_file.is_some() {
        return Err(RunSessionError::Usage(
            "config file cannot set both `prompt` and `prompt_file`".into(),
        ));
    }

    let socket = match flags.socket.or(config.socket) {
        Some(named) => identity::check_socket(&named)
            .map_err(|refusal| RunSessionError::PathRefused(refusal.to_string()))?,
        None => identity::resolve_socket_path(),
    };

    let raw_project_dir = flags
        .project_dir
        .or(config.project_dir)
        .ok_or_else(|| RunSessionError::Usage("--project-dir is required".into()))?;
    identity::check_not_old_harness(&raw_project_dir)
        .map_err(|refusal| RunSessionError::PathRefused(refusal.to_string()))?;
    let project_dir = std::fs::canonicalize(&raw_project_dir).map_err(|err| {
        RunSessionError::Usage(format!(
            "--project-dir `{}` could not be resolved: {err}",
            raw_project_dir.display()
        ))
    })?;
    if !project_dir.is_dir() {
        return Err(RunSessionError::Usage(format!(
            "--project-dir `{}` is not a directory",
            project_dir.display()
        )));
    }
    identity::check_not_old_harness(&project_dir)
        .map_err(|refusal| RunSessionError::PathRefused(refusal.to_string()))?;

    let prompt_raw = if let Some(text) = flags.prompt {
        text
    } else if let Some(path) = flags.prompt_file {
        read_bounded_utf8(&path, MAX_PROMPT_BYTES, "prompt file")?
    } else if let Some(text) = config.prompt {
        text
    } else if let Some(path) = config.prompt_file {
        read_bounded_utf8(&path, MAX_PROMPT_BYTES, "prompt file")?
    } else {
        return Err(RunSessionError::Usage(
            "one of --prompt or --prompt-file is required".into(),
        ));
    };
    let prompt = validate_prompt(prompt_raw)?;

    let provider = resolve_provider(flags.provider.or(config.provider))?;

    let model = match flags.model.or(config.model) {
        Some(raw) => Some(validate_model(&raw)?),
        None => None,
    };

    let effort = match flags.effort.or(config.effort) {
        Some(raw) => Some(validate_effort(&raw)?),
        None => None,
    };

    let profile = match flags.profile.or(config.profile) {
        Some(raw) => Some(
            session_profile::resolve_profile(provider, Some(&raw))
                .map_err(RunSessionError::Usage)?,
        ),
        None => None,
    };

    let timeout_secs = resolve_timeout_secs(flags.timeout_secs.or(config.timeout_secs))?;

    let poll_ms = flags.poll_ms.or(config.poll_ms).unwrap_or(DEFAULT_POLL_MS);
    if !(MIN_POLL_MS..=MAX_POLL_MS).contains(&poll_ms) {
        return Err(RunSessionError::Usage(format!(
            "--poll-ms must be between {MIN_POLL_MS} and {MAX_POLL_MS} ms"
        )));
    }

    let tag = match flags.tag.or(config.tag) {
        Some(raw) => validate_tag(&raw)?,
        None => DEFAULT_TAG.to_string(),
    };

    let expect_daemon_pid = flags.expect_daemon_pid.or(config.expect_daemon_pid);
    if expect_daemon_pid == Some(0) {
        return Err(RunSessionError::Usage(
            "--expect-daemon-pid must be greater than 0".into(),
        ));
    }

    Ok(ValidatedRunSession {
        socket,
        project_dir,
        prompt,
        provider,
        model,
        effort,
        profile,
        timeout: Duration::from_secs(timeout_secs),
        poll_interval: Duration::from_millis(poll_ms),
        tag,
        expect_daemon_pid,
        reconnect: Duration::from_secs(config.reconnect_secs.unwrap_or(DEFAULT_RECONNECT_SECS)),
    })
}

fn rpc_call(
    transport: &mut dyn RpcTransport,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, RunSessionError> {
    let response = transport
        .call(method, params, timeout)
        .map_err(|err| RunSessionError::Transport(format!("{method} transport error: {err}")))?;
    if let Some(error) = response.error {
        return Err(RunSessionError::Rpc(format!(
            "{method} refused (code {}): {}",
            error.code, error.message
        )));
    }
    Ok(response.result.unwrap_or(Value::Null))
}

fn provider_health_key(provider: SessionProvider) -> &'static str {
    match provider {
        SessionProvider::Claude => "provider_claude_available",
        SessionProvider::Codex => "provider_codex_available",
        SessionProvider::Pioneer => "provider_pioneer_available",
        SessionProvider::OpenRouter => "provider_openrouter_available",
        SessionProvider::Bedrock => "provider_bedrock_available",
        SessionProvider::Local => "provider_local_available",
        SessionProvider::Antigravity => "provider_antigravity_available",
        SessionProvider::CodexAppServer => "provider_codex_app_server_available",
        SessionProvider::Harness => "provider_harness_available",
    }
}

fn verify_health(
    transport: &mut dyn RpcTransport,
    req: &ValidatedRunSession,
) -> Result<(), RunSessionError> {
    let health = rpc_call(transport, "GetHealthStatus", Value::Null, HEALTH_RPC_TIMEOUT)?;
    if let Some(expected_pid) = req.expect_daemon_pid {
        let actual_pid = health
            .get("daemon_pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        if actual_pid != Some(expected_pid) {
            return Err(RunSessionError::Rpc(format!(
                "daemon pid mismatch: expected {expected_pid}, got {actual_pid:?}"
            )));
        }
    }
    if let Some(fence) = health.get("worker_fs_isolation") {
        let mode = fence.get("mode").and_then(Value::as_str);
        let state = fence.get("state").and_then(Value::as_str);
        if mode != Some("enforce") || state != Some("enforcing") {
            let reason = fence
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(RunSessionError::Rpc(format!(
                "worker_fs_isolation is not enforcing (mode={mode:?}, state={state:?}, reason={reason})"
            )));
        }
    }
    let avail_key = provider_health_key(req.provider);
    if health.get(avail_key).and_then(Value::as_bool) == Some(false) {
        return Err(RunSessionError::Rpc(format!(
            "provider {:?} is not available on the daemon ({avail_key}=false)",
            req.provider
        )));
    }
    Ok(())
}

fn ensure_project_id(
    transport: &mut dyn RpcTransport,
    project_dir: &Path,
) -> Result<Uuid, RunSessionError> {
    let path_str = project_dir.to_str().ok_or_else(|| {
        RunSessionError::Usage(format!(
            "--project-dir `{}` is not valid UTF-8",
            project_dir.display()
        ))
    })?;
    let projects = rpc_call(transport, "ListProjects", Value::Null, PROJECT_RPC_TIMEOUT)?;
    let mut existing_names = std::collections::BTreeSet::new();
    if let Some(list) = projects.as_array() {
        for item in list {
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                existing_names.insert(name.to_string());
            }
            if item.get("path").and_then(Value::as_str) == Some(path_str)
                && let Some(id_str) = item.get("id").and_then(Value::as_str)
                && let Ok(id) = Uuid::parse_str(id_str)
            {
                return Ok(id);
            }
        }
    }
    let base_name = project_dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("project");
    let project_name = if existing_names.contains(base_name) {
        let digest = hex::encode(Sha256::digest(path_str.as_bytes()));
        format!("{base_name}-{}", &digest[..8])
    } else {
        base_name.to_string()
    };
    let created = rpc_call(
        transport,
        "CreateProject",
        json!({ "name": project_name, "path": path_str }),
        PROJECT_RPC_TIMEOUT,
    )?;
    let id_str = created
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| RunSessionError::Rpc("CreateProject response missing `id`".into()))?;
    Uuid::parse_str(id_str)
        .map_err(|err| RunSessionError::Rpc(format!("CreateProject returned invalid id `{id_str}`: {err}")))
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SessionUsage {
    num_turns: Option<u32>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_prompt_tokens: Option<u64>,
    total_input_tokens: Option<u64>,
    total_output_tokens: Option<u64>,
    total_cache_creation_tokens: Option<u64>,
    total_cache_read_tokens: Option<u64>,
    cost_usd: Option<f64>,
}

#[derive(Debug, Clone)]
struct ObservedSession {
    usage: SessionUsage,
    status: SessionStatus,
    stop_reason: Option<String>,
    provider: SessionProvider,
    model: Option<String>,
    profile: Option<SessionProfileId>,
}

fn is_settled(status: SessionStatus) -> bool {
    status.is_terminal() || matches!(status, SessionStatus::Deleted)
}

fn fetch_session(
    transport: &mut dyn RpcTransport,
    session_id: Uuid,
    default_provider: SessionProvider,
    timeout: Duration,
) -> Result<ObservedSession, RunSessionError> {
    let value = rpc_call(
        transport,
        "GetSession",
        json!({ "session_id": session_id }),
        timeout,
    )?;
    let status_val = value
        .get("status")
        .cloned()
        .ok_or_else(|| RunSessionError::Rpc("GetSession response missing `status`".into()))?;
    let status: SessionStatus = serde_json::from_value(status_val)
        .map_err(|err| RunSessionError::Rpc(format!("GetSession returned invalid status: {err}")))?;
    let stop_reason = value
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let provider = value
        .get("provider")
        .cloned()
        .and_then(|v| serde_json::from_value::<SessionProvider>(v).ok())
        .unwrap_or(default_provider);
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let profile = value
        .get("profile")
        .and_then(|raw| SessionProfileId::deserialize(raw).ok());
    Ok(ObservedSession {
        usage: serde_json::from_value(value)
            .map_err(|err| RunSessionError::Rpc(format!("GetSession returned invalid usage: {err}")))?,
        status,
        stop_reason,
        provider,
        model,
        profile,
    })
}

fn event_marked_truncated(ev: &ConversationEvent) -> Option<String> {
    if let Some(offload_id) = ev.offload_id.as_deref().filter(|s| !s.trim().is_empty()) {
        return Some(format!("reply offloaded ({offload_id})"));
    }
    if let Some(meta) = ev.metadata.as_deref()
        && meta.get("truncated").and_then(Value::as_bool) == Some(true)
    {
        return Some("reply metadata marked truncated".to_string());
    }
    None
}

fn fetch_last_reply_outcome(
    transport: &mut dyn RpcTransport,
    session_id: Uuid,
) -> (Option<String>, ReplyStatus, Option<String>) {
    let value = match rpc_call(
        transport,
        "GetConversation",
        json!({ "session_id": session_id }),
        CONVERSATION_RPC_TIMEOUT,
    ) {
        Ok(value) => value,
        Err(err) => {
            let detail = match err {
                RunSessionError::Usage(m)
                | RunSessionError::PathRefused(m)
                | RunSessionError::Rpc(m)
                | RunSessionError::Transport(m) => m,
                RunSessionError::Help => "unavailable".to_string(),
            };
            return (None, ReplyStatus::Unavailable, Some(detail));
        }
    };
    let events: Vec<ConversationEvent> = match serde_json::from_value(value) {
        Ok(events) => events,
        Err(err) => {
            return (
                None,
                ReplyStatus::Unavailable,
                Some(format!("GetConversation returned invalid events: {err}")),
            );
        }
    };
    let Some(ev) = events.iter().rev().find(|ev| ev.is_agent_reply()) else {
        return (
            None,
            ReplyStatus::Missing,
            Some("no assistant reply recorded".to_string()),
        );
    };
    if ev.content.is_empty() {
        return (
            None,
            ReplyStatus::Missing,
            Some("assistant reply was empty".to_string()),
        );
    }
    if let Some(detail) = event_marked_truncated(ev) {
        return (
            Some(ev.content.clone()),
            ReplyStatus::Truncated,
            Some(detail),
        );
    }
    (Some(ev.content.clone()), ReplyStatus::Present, None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopOutcome {
    Settled,
    TimedOut,
    SignalInterrupted,
    DaemonGone,
}

fn classify_outcome(observed: &ObservedSession, stop: StopOutcome) -> (u8, String, bool) {
    match stop {
        StopOutcome::TimedOut => (EXIT_TIMEOUT, "time_limit_exceeded".to_string(), true),
        // The session's state is unknown, so none of the session codes fits.
        StopOutcome::DaemonGone => (EXIT_ERROR, "daemon_gone".to_string(), false),
        StopOutcome::SignalInterrupted => (
            EXIT_INTERRUPTED,
            observed
                .stop_reason
                .clone()
                .unwrap_or_else(|| "signal_interrupted".to_string()),
            false,
        ),
        StopOutcome::Settled => match observed.status {
            SessionStatus::Completed => (EXIT_COMPLETED, "completed".to_string(), false),
            SessionStatus::Failed => (
                EXIT_FAILED,
                observed
                    .stop_reason
                    .clone()
                    .unwrap_or_else(|| "session_failed".to_string()),
                false,
            ),
            SessionStatus::Interrupted => (
                EXIT_INTERRUPTED,
                observed
                    .stop_reason
                    .clone()
                    .unwrap_or_else(|| "session_interrupted".to_string()),
                false,
            ),
            SessionStatus::Archived => (
                EXIT_FAILED,
                observed
                    .stop_reason
                    .clone()
                    .unwrap_or_else(|| "session_archived".to_string()),
                false,
            ),
            SessionStatus::Deleted => (
                EXIT_FAILED,
                observed
                    .stop_reason
                    .clone()
                    .unwrap_or_else(|| "session_deleted".to_string()),
                false,
            ),
            _ => (
                EXIT_FAILED,
                observed
                    .stop_reason
                    .clone()
                    .unwrap_or_else(|| "unexpected_session_status".to_string()),
                false,
            ),
        },
    }
}

fn sleep_interruptible(duration: Duration, stop_flag: Option<&AtomicBool>) {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        if stop_flag.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            return;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(SLEEP_SLICE));
    }
}

/// Send graceful `InterruptSession` (retrying while a paused daemon recovers),
/// wait briefly for settlement, and escalate to `InterruptSessionNow` with the
/// required `confirmation: "INTERRUPT NOW"` if the session is still live.
fn interrupt_and_settle(
    transport: &mut dyn RpcTransport,
    session_id: Uuid,
    default_provider: SessionProvider,
    latest: &mut ObservedSession,
    stderr: &mut dyn Write,
) {
    let retry_deadline = Instant::now() + INTERRUPT_RETRY_BUDGET;
    let mut graceful_delivered = false;
    while Instant::now() < retry_deadline {
        let left = retry_deadline.saturating_duration_since(Instant::now());
        let budget = left.min(INTERRUPT_RPC_TIMEOUT).max(POLL_RPC_MIN_TIMEOUT);
        match rpc_call(
            transport,
            "InterruptSession",
            json!({ "session_id": session_id }),
            budget,
        ) {
            Ok(_) => {
                graceful_delivered = true;
                break;
            }
            Err(RunSessionError::Rpc(msg)) => {
                let _ = writeln!(stderr, "seed-rpc run-session: {msg}");
                break;
            }
            Err(RunSessionError::Transport(_)) => {
                std::thread::sleep(INTERRUPT_RETRY_BACKOFF);
            }
            Err(_) => break,
        }
    }

    if graceful_delivered {
        let settle_deadline = Instant::now() + INTERRUPT_SETTLE_WAIT;
        while Instant::now() < settle_deadline {
            if let Ok(polled) = fetch_session(
                transport,
                session_id,
                default_provider,
                INTERRUPT_RPC_TIMEOUT,
            ) {
                *latest = polled;
                if is_settled(latest.status) {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    if !is_settled(latest.status) {
        let force_deadline = Instant::now() + INTERRUPT_RETRY_BUDGET;
        while Instant::now() < force_deadline {
            let left = force_deadline.saturating_duration_since(Instant::now());
            let budget = left.min(INTERRUPT_RPC_TIMEOUT).max(POLL_RPC_MIN_TIMEOUT);
            match rpc_call(
                transport,
                "InterruptSessionNow",
                json!({
                    "session_id": session_id,
                    "confirmation": INTERRUPT_NOW_CONFIRMATION,
                }),
                budget,
            ) {
                Ok(_) => break,
                Err(RunSessionError::Rpc(msg)) => {
                    let _ = writeln!(stderr, "seed-rpc run-session: {msg}");
                    break;
                }
                Err(RunSessionError::Transport(_)) => {
                    std::thread::sleep(INTERRUPT_RETRY_BACKOFF);
                }
                Err(_) => break,
            }
        }
        if let Ok(polled) = fetch_session(
            transport,
            session_id,
            default_provider,
            INTERRUPT_RPC_TIMEOUT,
        ) {
            *latest = polled;
        }
    }
}

/// Run one validated session over `transport`, returning the exit code and the
/// structured [`RunSessionOutput`].
pub fn execute(
    req: &ValidatedRunSession,
    transport: &mut dyn RpcTransport,
) -> Result<(u8, RunSessionOutput), RunSessionError> {
    let mut sink = std::io::sink();
    execute_with_stop_flag(req, transport, None, &mut sink)
}

/// Run one validated session with an optional external stop flag (e.g. `SIGTERM`
/// / `SIGINT`) and diagnostic writer. Once `LaunchSession` succeeds, transient
/// poll errors are retried until the time limit or signal, an interrupt is
/// attempted at the limit/signal, and a JSON result object is always produced.
/// The retries also end once nothing has listened on the daemon's socket for
/// `PINNED_DAEMON_GONE_AFTER` (pinned daemon) or `reconnect` (any other).
pub fn execute_with_stop_flag(
    req: &ValidatedRunSession,
    transport: &mut dyn RpcTransport,
    stop_flag: Option<&AtomicBool>,
    stderr: &mut dyn Write,
) -> Result<(u8, RunSessionOutput), RunSessionError> {
    verify_health(transport, req)?;
    let project_id = ensure_project_id(transport, &req.project_dir)?;
    let working_dir = req.project_dir.to_str().ok_or_else(|| {
        RunSessionError::Usage(format!(
            "--project-dir `{}` is not valid UTF-8",
            req.project_dir.display()
        ))
    })?;

    let mut launch_params = serde_json::Map::new();
    launch_params.insert("query".into(), json!(req.prompt));
    launch_params.insert("working_dir".into(), json!(working_dir));
    launch_params.insert("project_id".into(), json!(project_id));
    launch_params.insert("provider".into(), json!(req.provider));
    launch_params.insert("tags".into(), json!([req.tag]));
    if let Some(model) = &req.model {
        launch_params.insert("model".into(), json!(model));
    }
    if let Some(effort) = &req.effort {
        launch_params.insert("effort".into(), json!(effort));
    }
    if let Some(profile) = req.profile {
        launch_params.insert("profile".into(), json!(profile));
    }

    let started = Instant::now();
    let launch_res = rpc_call(
        transport,
        "LaunchSession",
        Value::Object(launch_params),
        LAUNCH_RPC_TIMEOUT,
    )?;
    let sid_str = launch_res
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| RunSessionError::Rpc("LaunchSession response missing `session_id`".into()))?;
    let session_id = Uuid::parse_str(sid_str).map_err(|err| {
        RunSessionError::Rpc(format!(
            "LaunchSession returned invalid session_id `{sid_str}`: {err}"
        ))
    })?;

    let deadline = Instant::now() + req.timeout;
    let mut observed = ObservedSession {
        usage: SessionUsage::default(),
        status: SessionStatus::Running,
        stop_reason: None,
        provider: req.provider,
        model: req.model.clone(),
        profile: req.profile,
    };
    let mut logged_poll_error = false;
    let pinned = req.expect_daemon_pid.is_some();
    let gone_after = if pinned {
        PINNED_DAEMON_GONE_AFTER
    } else {
        req.reconnect
    };
    let mut gone_since = None;

    let stop_outcome = loop {
        if stop_flag.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            interrupt_and_settle(transport, session_id, req.provider, &mut observed, stderr);
            break StopOutcome::SignalInterrupted;
        }
        let now = Instant::now();
        if transport.daemon_listening() {
            gone_since = None;
        } else if pinned || now < deadline {
            // Past the limit, an unpinned run still tries to interrupt below.
            if gone_since.get_or_insert(now).elapsed() >= gone_after {
                let _ = writeln!(
                    stderr,
                    "seed-rpc run-session: nothing has listened on the daemon socket for {} s; giving up",
                    gone_after.as_secs()
                );
                break StopOutcome::DaemonGone;
            }
            let pause = Duration::from_millis(DEFAULT_POLL_MS);
            sleep_interruptible(req.poll_interval.min(pause), stop_flag);
            continue;
        }
        let remaining = deadline.saturating_duration_since(now);
        let call_budget = remaining
            .min(POLL_RPC_MAX_TIMEOUT)
            .max(POLL_RPC_MIN_TIMEOUT);

        match fetch_session(transport, session_id, req.provider, call_budget) {
            Ok(current) => {
                observed = current;
                logged_poll_error = false;
                if is_settled(observed.status) {
                    break StopOutcome::Settled;
                }
            }
            Err(err) => {
                if !logged_poll_error {
                    let msg = match err {
                        RunSessionError::Usage(m)
                        | RunSessionError::PathRefused(m)
                        | RunSessionError::Rpc(m)
                        | RunSessionError::Transport(m) => m,
                        RunSessionError::Help => String::new(),
                    };
                    if !msg.is_empty() {
                        let _ = writeln!(stderr, "seed-rpc run-session: transient poll error (retrying): {msg}");
                    }
                    logged_poll_error = true;
                }
            }
        }

        if stop_flag.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            interrupt_and_settle(transport, session_id, req.provider, &mut observed, stderr);
            break StopOutcome::SignalInterrupted;
        }

        let after_poll = Instant::now();
        if after_poll >= deadline {
            interrupt_and_settle(transport, session_id, req.provider, &mut observed, stderr);
            break StopOutcome::TimedOut;
        }

        let sleep_for = req.poll_interval.min(deadline.saturating_duration_since(after_poll));
        if !sleep_for.is_zero() {
            sleep_interruptible(sleep_for, stop_flag);
        }
    };

    let wall_time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (last_reply, reply_status, reply_detail) = if stop_outcome == StopOutcome::DaemonGone {
        (
            None,
            ReplyStatus::Unavailable,
            Some("daemon_gone".to_string()),
        )
    } else {
        fetch_last_reply_outcome(transport, session_id)
    };
    let (exit_code, reason, timed_out) = classify_outcome(&observed, stop_outcome);
    let usage = observed.usage;
    let output = RunSessionOutput {
        session_id,
        status: observed.status,
        reason,
        timed_out,
        last_reply,
        reply_status,
        reply_detail,
        provider: observed.provider,
        model: observed.model.or_else(|| req.model.clone()),
        profile: observed
            .profile
            .or(req.profile)
            .unwrap_or_else(|| session_profile::default_profile_for(observed.provider)),
        stop_reason: observed.stop_reason,
        num_turns: usage.num_turns,
        // Stream totals can survive interruption even without a final provider result.
        input_tokens: usage.total_prompt_tokens.or(usage.input_tokens).or(usage.total_input_tokens),
        output_tokens: usage.total_output_tokens.or(usage.output_tokens),
        cache_creation_tokens: usage.total_cache_creation_tokens,
        cache_read_tokens: usage.total_cache_read_tokens,
        cost_usd: usage.cost_usd,
        wall_time_ms,
    };
    Ok((exit_code, output))
}

/// CLI entrypoint for `seed-rpc run-session ...`.
pub fn cli_main(
    args: &[String],
    stdin: impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> u8 {
    let flags = match parse_cli_flags(args) {
        Ok(flags) => flags,
        Err(error) => return report_error(error, stderr),
    };
    if flags.help {
        let _ = writeln!(stderr, "{USAGE}");
        return EXIT_COMPLETED;
    }
    if flags.describe_provider {
        return run_describe_provider(flags, stdout, stderr);
    }

    let req = match validate_flags(flags) {
        Ok(req) => req,
        Err(error) => return report_error(error, stderr),
    };

    #[cfg(unix)]
    let mut transport = {
        let key = match crate::agent_rpc_client::read_launcher_operator_key(stdin) {
            Ok(key) => key,
            Err(err) => {
                let _ = writeln!(
                    stderr,
                    "seed-rpc run-session: failed to read operator key from stdin: {err}"
                );
                return EXIT_ERROR;
            }
        };
        install_stop_signal_handlers();
        UnixOperatorTransport {
            socket: req.socket.clone(),
            key,
        }
    };

    #[cfg(not(unix))]
    {
        let _ = (stdin, req);
        let _ = writeln!(
            stderr,
            "seed-rpc run-session: Unix sockets are required on this platform"
        );
        return EXIT_ERROR;
    }

    #[cfg(unix)]
    run_with_transport(
        &req,
        &mut transport,
        Some(&SIGNAL_STOP_REQUESTED),
        stdout,
        stderr,
    )
}

fn run_describe_provider(
    flags: CliFlags,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> u8 {
    let config = match &flags.config {
        Some(path) => match load_config_file(path) {
            Ok(cfg) => cfg,
            Err(error) => return report_error(error, stderr),
        },
        None => RunSessionConfigFile::default(),
    };
    let provider = match resolve_provider(flags.provider.or(config.provider)) {
        Ok(provider) => provider,
        Err(error) => return report_error(error, stderr),
    };
    if let Some(raw_profile) = flags.profile.or(config.profile)
        && let Err(err) = session_profile::resolve_profile(provider, Some(&raw_profile))
    {
        return report_error(RunSessionError::Usage(err), stderr);
    }
    let timeout_secs = match resolve_timeout_secs(flags.timeout_secs.or(config.timeout_secs)) {
        Ok(secs) => secs,
        Err(error) => return report_error(error, stderr),
    };
    let stop_secs = config.owner_stop_secs.unwrap_or(DEFAULT_OWNER_STOP_SECS);
    let desc = OwnRunDescription {
        provider: describe_provider(provider),
        daemon_run_limit_secs: timeout_secs + stop_secs,
        daemon_stop_within_secs: stop_secs,
    };
    match serde_json::to_string(&desc) {
        Ok(line) => {
            if let Err(err) = writeln!(stdout, "{line}") {
                let _ = writeln!(stderr, "seed-rpc run-session: output error: {err}");
                return EXIT_ERROR;
            }
            EXIT_COMPLETED
        }
        Err(err) => {
            let _ = writeln!(
                stderr,
                "seed-rpc run-session: failed to serialize provider description: {err}"
            );
            EXIT_ERROR
        }
    }
}

fn report_error(error: RunSessionError, stderr: &mut impl Write) -> u8 {
    if matches!(error, RunSessionError::Help) {
        let _ = writeln!(stderr, "{USAGE}");
        return EXIT_COMPLETED;
    }
    let code = error.exit_code();
    let msg = match error {
        RunSessionError::Usage(m)
        | RunSessionError::PathRefused(m)
        | RunSessionError::Rpc(m)
        | RunSessionError::Transport(m) => m,
        RunSessionError::Help => unreachable!(),
    };
    let _ = writeln!(stderr, "seed-rpc run-session: {msg}");
    if code == EXIT_ERROR {
        let _ = writeln!(stderr, "\n{USAGE}");
    }
    code
}

fn run_with_transport(
    req: &ValidatedRunSession,
    transport: &mut dyn RpcTransport,
    stop_flag: Option<&AtomicBool>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> u8 {
    match execute_with_stop_flag(req, transport, stop_flag, stderr) {
        Ok((exit_code, output)) => match serde_json::to_string(&output) {
            Ok(json_line) => {
                if let Err(err) = writeln!(stdout, "{json_line}") {
                    let _ = writeln!(stderr, "seed-rpc run-session: output error: {err}");
                    return EXIT_ERROR;
                }
                exit_code
            }
            Err(err) => {
                let _ = writeln!(
                    stderr,
                    "seed-rpc run-session: failed to serialize output: {err}"
                );
                EXIT_ERROR
            }
        },
        Err(error) => report_error(error, stderr),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    struct MockTransport {
        calls: Vec<(String, Value)>,
        responses: VecDeque<RpcResponse>,
    }

    impl MockTransport {
        fn new(responses: Vec<Value>) -> Self {
            Self {
                calls: Vec::new(),
                responses: responses
                    .into_iter()
                    .map(|result| RpcResponse::success(Some(json!(1)), result))
                    .collect(),
            }
        }
    }

    impl RpcTransport for MockTransport {
        fn call(
            &mut self,
            method: &str,
            params: Value,
            _timeout: Duration,
        ) -> std::io::Result<RpcResponse> {
            self.calls.push((method.to_string(), params));
            self.responses
                .pop_front()
                .ok_or_else(|| std::io::Error::other(format!("unexpected call `{method}`")))
        }
    }

    fn temp_project() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("seed-run-unit-")
            .tempdir_in("/tmp")
            .expect("temp project dir")
    }

    fn healthy_reply(provider_key: &str) -> Value {
        json!({
            "daemon_pid": 4242,
            "worker_fs_isolation": { "mode": "enforce", "state": "enforcing" },
            provider_key: true
        })
    }

    #[test]
    fn validates_provider_model_effort_timeout_and_config_overrides() {
        let dir = temp_project();
        let socket = dir.path().join("test.sock");
        let cfg_path = dir.path().join("run.json");
        std::fs::write(
            &cfg_path,
            serde_json::to_string(&json!({
                "socket": socket,
                "project_dir": dir.path(),
                "prompt": "from config",
                "provider": "codex",
                "model": "gpt-5.4",
                "effort": "HIGH",
                "timeout_secs": 90,
                "poll_ms": 100,
                "tag": "nightly"
            }))
            .unwrap(),
        )
        .unwrap();

        let parsed = parse_and_validate(&words(&[
            "--operator-key-stdin",
            "--config",
            cfg_path.to_str().unwrap(),
            "--effort",
            "xhigh",
        ]))
        .expect("config + CLI override parses");
        assert_eq!(parsed.provider, SessionProvider::Codex);
        assert_eq!(parsed.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(parsed.effort.as_deref(), Some("xhigh"));
        assert_eq!(parsed.prompt, "from config");
        assert_eq!(parsed.timeout, Duration::from_secs(90));
        assert_eq!(parsed.poll_interval, Duration::from_millis(100));
        assert_eq!(parsed.tag, "nightly");

        assert!(parse_and_validate(&words(&["--project-dir", dir.path().to_str().unwrap(), "--prompt", "hi"])).is_err());
        assert!(parse_and_validate(&words(&[
            "--operator-key-stdin",
            "--socket",
            socket.to_str().unwrap(),
            "--project-dir",
            dir.path().to_str().unwrap(),
            "--prompt",
            "hi",
            "--provider",
            "unknown-provider"
        ]))
        .is_err());
        assert!(parse_and_validate(&words(&[
            "--operator-key-stdin",
            "--socket",
            socket.to_str().unwrap(),
            "--project-dir",
            dir.path().to_str().unwrap(),
            "--prompt",
            "hi",
            "--effort",
            "--evil"
        ]))
        .is_err());
        assert!(parse_and_validate(&words(&[
            "--operator-key-stdin",
            "--socket",
            socket.to_str().unwrap(),
            "--project-dir",
            dir.path().to_str().unwrap(),
            "--prompt",
            "hi",
            "--timeout",
            "0"
        ]))
        .is_err());

        let bad_cfg = dir.path().join("bad.json");
        std::fs::write(&bad_cfg, r#"{"unknown_key": 1}"#).unwrap();
        assert!(parse_and_validate(&words(&[
            "--operator-key-stdin",
            "--config",
            bad_cfg.to_str().unwrap()
        ]))
        .is_err());
    }

    #[test]
    fn describe_gives_an_own_daemon_its_bounds() {
        let config = tempfile::NamedTempFile::new().unwrap();
        let path = config.path().to_str().unwrap();
        let describe = |json: &str, extra: &[&str]| {
            std::fs::write(path, json).unwrap();
            let mut args = words(&["--describe-provider", "--config", path]);
            args.extend(words(extra));
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let code = cli_main(&args, std::io::empty(), &mut stdout, &mut stderr);
            let out: Value = serde_json::from_slice(&stdout).unwrap_or(Value::Null);
            let bounds = (
                out["daemon_run_limit_secs"].as_u64(),
                out["daemon_stop_within_secs"].as_u64(),
            );
            (code, bounds)
        };

        assert_eq!(describe("{}", &[]), (EXIT_COMPLETED, (Some(150), Some(30))));
        let set = r#"{"timeout_secs": 100, "owner_stop_secs": 7}"#;
        assert_eq!(describe(set, &[]), (EXIT_COMPLETED, (Some(107), Some(7))));
        assert_eq!(
            describe(set, &["--timeout", "3"]),
            (EXIT_COMPLETED, (Some(10), Some(7)))
        );
        for refused in [r#"{"owner_stop_secs": 4}"#, r#"{"owner_stop_secs": 301}"#] {
            assert_eq!(describe(refused, &[]).0, EXIT_ERROR, "{refused}");
        }
        assert_eq!(describe("{}", &["--timeout", "0"]).0, EXIT_ERROR);
    }

    #[test]
    fn completed_session_extracts_last_agent_reply_skipping_provider_diagnostics() {
        let dir = temp_project();
        let sid = Uuid::new_v4();
        let pid = Uuid::new_v4();
        let req = ValidatedRunSession {
            socket: dir.path().join("s.sock"),
            project_dir: dir.path().canonicalize().unwrap(),
            prompt: "hello".into(),
            provider: SessionProvider::Antigravity,
            model: Some("gemini-4-neon-high".into()),
            effort: Some("high".into()),
            profile: None,
            timeout: Duration::from_secs(30),
            poll_interval: Duration::from_millis(20),
            tag: "cli".into(),
            expect_daemon_pid: Some(4242),
            reconnect: Duration::from_secs(DEFAULT_RECONNECT_SECS),
        };
        let mut mock = MockTransport::new(vec![
            healthy_reply("provider_antigravity_available"),
            json!([{ "id": pid, "name": "proj", "path": req.project_dir }]),
            json!({ "session_id": sid }),
            json!({ "id": sid, "status": "Running", "provider": "Antigravity" }),
            json!({
                "id": sid,
                "status": "Completed",
                "stop_reason": "end_turn",
                "provider": "Antigravity",
                "model": "gemini-4-neon-high",
                "input_tokens": 101,
                "output_tokens": 23,
                "total_cache_creation_tokens": 17,
                "total_cache_read_tokens": 0
            }),
            json!([
                {
                    "id": 1,
                    "session_id": sid,
                    "sequence": 1,
                    "event_type": "Message",
                    "role": "User",
                    "created_at": "2026-12-27T00:00:00Z",
                    "content": "hello",
                    "tool_name": null
                },
                {
                    "id": 2,
                    "session_id": sid,
                    "sequence": 2,
                    "event_type": "Message",
                    "role": "Assistant",
                    "created_at": "2026-12-27T00:00:01Z",
                    "content": "final answer",
                    "tool_name": null
                },
                {
                    "id": 3,
                    "session_id": sid,
                    "sequence": 3,
                    "event_type": "Message",
                    "role": "Assistant",
                    "created_at": "2026-12-27T00:00:02Z",
                    "content": "rate limit diagnostic",
                    "tool_name": null,
                    "metadata": { "provider_diagnostic": true }
                }
            ]),
        ]);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_with_transport(&req, &mut mock, None, &mut stdout, &mut stderr);
        assert_eq!(code, EXIT_COMPLETED, "stderr: {}", String::from_utf8_lossy(&stderr));
        let result: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(result["input_tokens"], 101);
        assert_eq!(result["output_tokens"], 23);
        assert_eq!(result["cache_creation_tokens"], 17);
        assert_eq!(result["cache_read_tokens"], 0);
        assert_eq!(result.get("cost_usd"), Some(&Value::Null));
        assert_eq!(result.get("num_turns"), Some(&Value::Null));
        assert!(result["wall_time_ms"].as_u64().is_some_and(|ms| ms > 0));
        let out: RunSessionOutput = serde_json::from_slice(&stdout).expect("json output");
        assert_eq!(out.session_id, sid);
        assert_eq!(out.status, SessionStatus::Completed);
        assert_eq!(out.reason, "completed");
        assert!(!out.timed_out);
        assert_eq!(out.last_reply.as_deref(), Some("final answer"));
        assert_eq!(out.reply_status, ReplyStatus::Present);
        assert_eq!(out.reply_detail, None);
        assert_eq!(out.provider, SessionProvider::Antigravity);
        assert_eq!(out.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(out.stop_reason.as_deref(), Some("end_turn"));
        let launch_call = mock
            .calls
            .iter()
            .find(|(m, _)| m == "LaunchSession")
            .expect("LaunchSession called");
        assert_eq!(launch_call.1["provider"], "Antigravity");
        assert_eq!(launch_call.1["model"], "gemini-4-neon-high");
        assert_eq!(launch_call.1["effort"], "high");
    }

    #[test]
    fn failed_interrupted_and_timed_out_have_distinct_exit_codes_and_named_reasons() {
        let dir = temp_project();
        let base_req = ValidatedRunSession {
            socket: dir.path().join("s.sock"),
            project_dir: dir.path().canonicalize().unwrap(),
            prompt: "test".into(),
            provider: SessionProvider::Claude,
            model: None,
            effort: None,
            profile: None,
            timeout: Duration::from_secs(1),
            poll_interval: Duration::from_millis(20),
            tag: "cli".into(),
            expect_daemon_pid: None,
            reconnect: Duration::from_secs(DEFAULT_RECONNECT_SECS),
        };
        let pid = Uuid::new_v4();

        // Failed
        let sid_fail = Uuid::new_v4();
        let mut mock_fail = MockTransport::new(vec![
            healthy_reply("provider_claude_available"),
            json!([{ "id": pid, "name": "proj", "path": base_req.project_dir }]),
            json!({ "session_id": sid_fail }),
            json!({ "id": sid_fail, "status": "Failed", "stop_reason": "provider_error", "provider": "Claude" }),
            json!([]),
        ]);
        let (code_fail, out_fail) = execute(&base_req, &mut mock_fail).expect("failed outcome");
        assert_eq!(code_fail, EXIT_FAILED);
        assert_eq!(out_fail.status, SessionStatus::Failed);
        assert_eq!(out_fail.reason, "provider_error");
        assert_eq!(out_fail.reply_status, ReplyStatus::Missing);
        assert!(!out_fail.timed_out);

        // Interrupted
        let sid_int = Uuid::new_v4();
        let mut mock_int = MockTransport::new(vec![
            healthy_reply("provider_claude_available"),
            json!([{ "id": pid, "name": "proj", "path": base_req.project_dir }]),
            json!({ "session_id": sid_int }),
            json!({
                "id": sid_int, "status": "Interrupted", "stop_reason": "operator_interrupted",
                "provider": "Claude", "total_prompt_tokens": 73, "total_output_tokens": 5
            }),
            json!([]),
        ]);
        let (code_int, out_int) = execute(&base_req, &mut mock_int).expect("interrupted outcome");
        assert_eq!(code_int, EXIT_INTERRUPTED);
        assert_eq!(out_int.status, SessionStatus::Interrupted);
        assert_eq!(out_int.reason, "operator_interrupted");
        assert!(!out_int.timed_out);
        let interrupted = serde_json::to_value(out_int).unwrap();
        assert_eq!(interrupted["input_tokens"], 73);
        assert_eq!(interrupted["output_tokens"], 5);

        // Timed out (triggers InterruptSession)
        let sid_to = Uuid::new_v4();
        let mut timeout_req = base_req.clone();
        timeout_req.timeout = Duration::from_millis(50);
        struct SlowMock {
            sid: Uuid,
            pid: Uuid,
            project_dir: PathBuf,
            interrupted: bool,
        }
        impl RpcTransport for SlowMock {
            fn call(
                &mut self,
                method: &str,
                _params: Value,
                _timeout: Duration,
            ) -> std::io::Result<RpcResponse> {
                let result = match method {
                    "GetHealthStatus" => healthy_reply("provider_claude_available"),
                    "ListProjects" => json!([{ "id": self.pid, "name": "proj", "path": self.project_dir }]),
                    "LaunchSession" => json!({ "session_id": self.sid }),
                    "GetSession" => {
                        if self.interrupted {
                            json!({ "id": self.sid, "status": "Interrupted", "stop_reason": "operator_interrupted", "provider": "Claude" })
                        } else {
                            json!({ "id": self.sid, "status": "Running", "provider": "Claude" })
                        }
                    }
                    "InterruptSession" => {
                        self.interrupted = true;
                        Value::Null
                    }
                    "GetConversation" => json!([]),
                    other => return Err(std::io::Error::other(format!("unexpected {other}"))),
                };
                Ok(RpcResponse::success(Some(json!(1)), result))
            }
        }
        let mut mock_to = SlowMock {
            sid: sid_to,
            pid,
            project_dir: timeout_req.project_dir.clone(),
            interrupted: false,
        };
        let (code_to, out_to) = execute(&timeout_req, &mut mock_to).expect("timeout outcome");
        assert_eq!(code_to, EXIT_TIMEOUT);
        assert!(out_to.timed_out);
        assert_eq!(out_to.reason, "time_limit_exceeded");
        assert!(mock_to.interrupted, "timeout must call InterruptSession");
    }

    #[test]
    fn profile_flag_and_config_validate_and_forward_to_launch_session() {
        let dir = temp_project();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let sock = dir.path().join("seedd.sock");

        // Unknown `--profile` is refused with known names for both parse_and_validate and --describe-provider.
        let bad_err = parse_and_validate(&words(&[
            "--operator-key-stdin",
            "--socket",
            sock.to_str().unwrap(),
            "--project-dir",
            proj.to_str().unwrap(),
            "--prompt",
            "PONG",
            "--provider",
            "Claude",
            "--profile",
            "bogus",
        ]))
        .unwrap_err();
        assert_eq!(bad_err.exit_code(), EXIT_ERROR);
        assert!(
            format!("{bad_err:?}").contains("known profiles: default, lean"),
            "got: {bad_err:?}"
        );

        let desc_flags = parse_cli_flags(&words(&[
            "--describe-provider",
            "--provider",
            "Harness",
            "--profile",
            "lean",
        ]))
        .expect("parse describe flags");
        let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
        assert_eq!(
            run_describe_provider(desc_flags, &mut out_buf, &mut err_buf),
            EXIT_ERROR
        );
        let desc_stderr = String::from_utf8(err_buf).unwrap();
        assert!(
            desc_stderr.contains("known profiles: default"),
            "got: {desc_stderr}"
        );

        // Valid `--profile lean` forwards `"profile": "lean"` to LaunchSession and projects `profile`.
        let req = parse_and_validate(&words(&[
            "--operator-key-stdin",
            "--socket",
            sock.to_str().unwrap(),
            "--project-dir",
            proj.to_str().unwrap(),
            "--prompt",
            "PONG",
            "--provider",
            "Claude",
            "--profile",
            "lean",
        ]))
        .expect("validate lean");
        assert_eq!(req.profile, Some(session_profile::SessionProfileId::Lean));

        let pid = Uuid::new_v4();
        let sid = Uuid::new_v4();
        let mut mock = MockTransport::new(vec![
            healthy_reply("provider_claude_available"),
            json!([{ "id": pid, "name": "proj", "path": req.project_dir }]),
            json!({ "session_id": sid }),
            json!({
                "id": sid,
                "status": "Completed",
                "provider": "Claude",
                "profile": "lean",
                "total_prompt_tokens": 100,
                "total_output_tokens": 4,
            }),
            json!([{ "id": 1, "event_type": "message", "role": "Assistant", "content": "PONG" }]),
        ]);
        let (code, out) = execute(&req, &mut mock).expect("execute lean");
        assert_eq!(code, EXIT_COMPLETED);
        assert_eq!(out.profile, session_profile::SessionProfileId::Lean);
        let (_, launch_params) = mock
            .calls
            .iter()
            .find(|(m, _)| m == "LaunchSession")
            .expect("LaunchSession called");
        assert_eq!(launch_params["profile"], "lean");
    }
}
