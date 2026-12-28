//! Shell execution tool with timeout, output cap, and env scrubbing.
//!
//! - 120-second default timeout, `timeout_secs` up to 600
//! - 1 MB output cap
//! - Environment scrubbed: only safe vars carried through

use super::{HarnessTool, ToolContext, custody_guard, truncation::truncate_text};
use crate::worker_isolation::HostToolFence;
use rsi_common::credential_file_guard::redact_registry_credentials;
use rsi_common::egress_policy::EgressMode;
use rsi_common::exec_target::ExecTarget;
use rsid_core::process_control::{
    CaptureError, CaptureLimits, EscapeSweep, ProcessContainment, SESSION_TOOL_MAX_STREAM_BYTES,
    SESSION_TOOL_TIMEOUT, capture_bounded,
};
use rsid_harness::types::ToolResult;
use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// The longest foreground `timeout_secs` a model may request (#3168). Longer
/// runs belong to `exec_command`.
const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_OUTPUT_BYTES: usize = SESSION_TOOL_MAX_STREAM_BYTES;
/// #6154: the error code (and message prefix) of a shell refused because its
/// sandbox execution scratch failed validation; never `process_limit`.
pub const EXECUTION_SCRATCH_ERROR_CODE: &str = "execution_scratch_unavailable";

fn repin_execution_scratch(
    pinned: &SandboxExecutionScratch,
) -> Result<Option<SandboxExecutionScratch>, String> {
    pinned
        .revalidate_or_repin()
        .map_err(|error| format!("{EXECUTION_SCRATCH_ERROR_CODE}: {error}"))
}

/// #3176: a container target's `shell` timeout is its per-call ceiling; a
/// `timeout_secs` argument may only lower it.
fn container_command_timeout(args: &serde_json::Value, ceiling_secs: u64) -> Duration {
    let secs = args
        .get("timeout_secs")
        .and_then(|value| value.as_u64())
        .map_or(ceiling_secs, |requested| requested.clamp(1, ceiling_secs));
    Duration::from_secs(secs)
}

fn command_timeout(args: &serde_json::Value, default: Duration) -> Duration {
    args.get("timeout_secs")
        .and_then(|value| value.as_u64())
        .map(|seconds| Duration::from_secs(seconds.clamp(1, MAX_TIMEOUT_SECS)))
        .unwrap_or(default.min(SESSION_TOOL_TIMEOUT))
}

use rsid_ops::shell_env::SAFE_ENV_VARS;

/// Non-interactive defaults every `shell` and `exec_command` launch gets when
/// the variable is otherwise unset (#3169): no pager to block on, no ANSI
/// colour in the transcript, a UTF-8 locale every image ships.
pub const NON_INTERACTIVE_ENV_DEFAULTS: [(&str, &str); 6] = [
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("NO_COLOR", "1"),
    ("LANG", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
];
/// `TERM` of a command on plain pipes. A PTY launch sets an xterm-like `TERM`.
pub const PIPE_TERM: &str = "dumb";

/// The daemon's value of every name a host command may inherit: the fixed
/// [`SAFE_ENV_VARS`] allowlist and the policy's extra names, never a
/// credential-looking one.
fn daemon_env_values(extra: &[String]) -> HashMap<String, String> {
    let extra = extra
        .iter()
        .map(String::as_str)
        .filter(|name| !rsi_common::harness_tool_policy::env_name_is_withheld(name));
    SAFE_ENV_VARS
        .iter()
        .copied()
        .chain(extra)
        .filter_map(|name| {
            rsi_common::identity::env_var(name)
                .ok()
                .map(|value| (name.to_string(), value))
        })
        .collect()
}

fn put_env(env: &mut Vec<(String, String)>, name: &str, value: String) {
    match env.iter_mut().find(|(existing, _)| existing == name) {
        Some(slot) => slot.1 = value,
        None => env.push((name.to_string(), value)),
    }
}

/// The environment of a host command: the fixed [`SAFE_ENV_VARS`] allowlist,
/// the policy's extra names (never a credential-looking one), then the
/// non-interactive defaults for what is still unset. `daemon_env` holds the
/// daemon's values (`daemon_env_values`).
///
/// #947: a value map, not a lookup closure, so the model-control constructor
/// trace can read `scoped_shell_command` and everything it calls (a call of a
/// parameter is refused there).
pub fn host_command_env(
    extra: &[String],
    tty: bool,
    daemon_env: &HashMap<String, String>,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    for name in SAFE_ENV_VARS {
        if let Some(value) = daemon_env.get(*name) {
            put_env(&mut env, name, value.clone());
        }
    }
    for name in extra {
        if rsi_common::harness_tool_policy::env_name_is_withheld(name) {
            continue;
        }
        if let Some(value) = daemon_env.get(name) {
            put_env(&mut env, name, value.clone());
        }
    }
    for (name, value) in NON_INTERACTIVE_ENV_DEFAULTS {
        if !env.iter().any(|(existing, _)| existing == name) {
            put_env(&mut env, name, value.to_string());
        }
    }
    if !tty {
        put_env(&mut env, "TERM", PIPE_TERM.to_string());
    }
    env
}

#[derive(Clone)]
pub struct ShellLaunchIdentity {
    pub session_id: Option<uuid::Uuid>,
    pub invocation_id: Option<uuid::Uuid>,
    pub execution_scratch: Option<SandboxExecutionScratch>,
    pub transport: Option<AgentShellTransport>,
    /// Session egress mode (#774). `offline` runs the command in an empty
    /// network namespace; `deny_private` leaves the shell's network untouched
    /// (systemd IP filtering is not enforced for user scopes, and builds and
    /// git need the network), so the shell is NOT covered by the private-range
    /// guard that protects network tools.
    pub egress: EgressMode,
    /// #3176: where the command runs. `Host` (the default) is the scoped local
    /// `bash -c`; `Container` is `docker -H <host> exec` into the validated
    /// container, with an explicit environment and no host `unshare` wrapper.
    pub exec_target: ExecTarget,
    /// #3176: stamps an `exec_command` command inside its container so a
    /// cancel can kill its whole tree there. Container targets only.
    pub exec_marker: Option<uuid::Uuid>,
    /// #3176: wrap the container command in `timeout -k 5 <secs>` so the limit
    /// is enforced inside the container too (`shell`; `None` for `exec_command`).
    pub container_timeout_secs: Option<u64>,
    /// #3162: the command wants a terminal. `exec_command` with `tty: true`
    /// launches it on a PTY; a container target adds `-t` to `docker exec`.
    pub tty: bool,
    /// #3169: extra environment names the session policy passes through to a
    /// host command, on top of [`SAFE_ENV_VARS`].
    pub env_passthrough: std::sync::Arc<[String]>,
    pub host_tool_fence: Option<HostToolFence>,
}

/// Per-launch transport, never inherited from the daemon environment or sent to containers.
#[derive(Clone)]
pub struct AgentShellTransport {
    pub token: rsi_common::rpc::AgentTransportBearer,
    pub socket: Option<std::path::PathBuf>,
}

impl ShellLaunchIdentity {
    /// An identity that runs on the daemon host.
    pub fn host(
        session_id: Option<uuid::Uuid>,
        invocation_id: Option<uuid::Uuid>,
        execution_scratch: Option<SandboxExecutionScratch>,
        egress: EgressMode,
    ) -> Self {
        Self {
            session_id,
            invocation_id,
            execution_scratch,
            transport: None,
            egress,
            exec_target: ExecTarget::Host,
            exec_marker: None,
            container_timeout_secs: None,
            tty: false,
            env_passthrough: std::sync::Arc::from([]),
            host_tool_fence: None,
        }
    }
}

/// argv that runs `command` with no network: a fresh user + network namespace
/// holds only a down loopback interface. Fails closed: when `unshare` or
/// unprivileged user namespaces are unavailable the command does not run.
fn offline_argv(command: &str) -> Vec<String> {
    [
        "--user",
        "--map-current-user",
        "--net",
        "--",
        "bash",
        "-c",
        command,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// The program that creates the empty network namespace.
const OFFLINE_NAMESPACE_PROGRAM: &str = "unshare";

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    /// Test seam: stand in for `unshare` so the fail-closed path can be driven
    /// on a host that does have user namespaces.
    static OFFLINE_PROGRAM_OVERRIDE: std::cell::RefCell<Option<&'static str>> =
        const { std::cell::RefCell::new(None) };
}

fn offline_namespace_program() -> &'static str {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(program) = OFFLINE_PROGRAM_OVERRIDE.with(|cell| *cell.borrow()) {
        return program;
    }
    OFFLINE_NAMESPACE_PROGRAM
}

pub fn scoped_shell_command(
    command: &str,
    working_dir: &Path,
    identity: &ShellLaunchIdentity,
) -> Result<tokio::process::Command, String> {
    if let ExecTarget::Container(target) = &identity.exec_target {
        // The container workdir is the caller's `working_dir`, read as a path
        // inside the container; the host path never reaches the docker client.
        let workdir = super::exec_target::container_workdir(working_dir)?;
        return super::exec_target::scoped_container_command(
            target,
            &workdir,
            command,
            identity,
            identity.container_timeout_secs,
        );
    }
    let daemon_env = daemon_env_values(&identity.env_passthrough);
    let env = host_command_env(&identity.env_passthrough, identity.tty, &daemon_env);
    // Only `enforce` gives a session a host tool fence.
    let shell_level = identity
        .host_tool_fence
        .as_ref()
        .map(|_| rsid_ops::shell_env::FENCED_SHELL_LEVEL);

    let limits = rsid_ops::process_scope::WorkerScopeLimits::from_launcher_snapshot()
        .map_err(|error| error.to_string())?;
    let offline = identity.egress == EgressMode::Offline;
    let program = std::ffi::OsStr::new(if offline {
        offline_namespace_program()
    } else {
        "bash"
    });
    let fenced = identity
        .host_tool_fence
        .as_ref()
        .map(|fence| fence.scoped_program(program))
        .transpose()
        .map_err(crate::worker_isolation::unconfinable)?;
    let scoped = rsid_ops::process_scope::ScopedWorkerCommand::new(
        fenced.as_ref().map_or(program, |fenced| fenced.program()),
        identity.invocation_id.unwrap_or_else(uuid::Uuid::new_v4),
        limits,
    )
    .map_err(|error| error.to_string())?;
    let mut cmd = scoped.into_command();
    if let Some(fenced) = &fenced {
        fenced.finish(&mut cmd);
    }
    if offline {
        cmd.args(offline_argv(command));
    } else {
        cmd.args(["-c", command]);
    }
    cmd.current_dir(working_dir).env_clear();
    for (key, value) in &env {
        cmd.env(key, value);
    }
    cmd.envs(shell_level);
    if fenced.is_some() {
        cmd.env_remove("SSH_AUTH_SOCK");
    }
    if let (Some(session_id), Some(_)) = (identity.session_id, &identity.execution_scratch) {
        let git_env = env
            .iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect::<Vec<_>>();
        cmd.envs(rsid_core::git_worker_identity::fallback(
            working_dir,
            session_id,
            &git_env,
        ));
    }
    cmd.env(
        rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
        rsi_common::identity::process_ownership_namespace(),
    );
    if let Some(session_id) = identity.session_id {
        cmd.env(rsi_common::identity::ENV_SESSION_ID, session_id.to_string());
    }
    if let Some(invocation_id) = identity.invocation_id {
        cmd.env(
            rsi_common::identity::ENV_MODEL_INVOCATION_ID,
            invocation_id.to_string(),
        );
    }
    if let Some(transport) = &identity.transport {
        cmd.env(
            rsi_common::identity::ENV_SESSION_TOKEN,
            transport.token.expose_for_transport(),
        );
        if let Some(socket) = &transport.socket {
            cmd.env(rsi_common::identity::ENV_SOCKET, socket);
            cmd.env("SEED_DAEMON_SOCKET_PATH", socket);
        }
    }
    if let Some(pinned) = &identity.execution_scratch {
        // #6154: a scratch directory a job of this sandbox recreated is
        // re-pinned for this command instead of refusing the shell for the
        // rest of the session; a real identity mismatch is still refused,
        // under its own code.
        let repinned = repin_execution_scratch(pinned)?;
        let scratch = repinned.as_ref().unwrap_or(pinned);
        cmd.env(rsi_common::identity::ENV_CARGO_TARGET_DIR, scratch.target());
        cmd.envs(scratch.temp_env());
        scratch.stamp_build_env(&mut cmd);
        // The session's start said why a pin cannot be met.
        let root = scratch.root().to_path_buf();
        let facts = crate::worker_isolation::scratch_facts(root, scratch);
        let _ = crate::worker_isolation::pinned_toolchain::put_first(&mut cmd, &facts);
    }
    Ok(cmd)
}

pub struct ShellTool {
    timeout: Duration,
    session_id: Option<uuid::Uuid>,
    invocation_id: Option<uuid::Uuid>,
    execution_scratch: Option<SandboxExecutionScratch>,
    transport: Option<AgentShellTransport>,
    /// #3176: `Host` unless the session is bound to a container.
    exec_target: ExecTarget,
    /// #3165: the custody scan guards only commands inside this base.
    sandbox_base: std::path::PathBuf,
    host_tool_fence: Option<HostToolFence>,
}

impl Default for ShellTool {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            session_id: None,
            invocation_id: None,
            execution_scratch: None,
            transport: None,
            exec_target: ExecTarget::Host,
            sandbox_base: rsi_common::boundary_mail_hook::sandbox_base(),
            host_tool_fence: None,
        }
    }
}

impl ShellTool {
    pub fn with_host_tool_fence(mut self, fence: Option<HostToolFence>) -> Self {
        self.host_tool_fence = fence;
        self
    }

    pub fn with_transport(mut self, transport: Option<AgentShellTransport>) -> Self {
        self.transport = transport;
        self
    }
    pub fn new(
        session_id: Option<uuid::Uuid>,
        invocation_id: Option<uuid::Uuid>,
        execution_scratch: Option<SandboxExecutionScratch>,
    ) -> Self {
        Self {
            session_id,
            invocation_id,
            execution_scratch,
            ..Self::default()
        }
    }

    /// #3176: run this tool's commands in the container instead of on the host.
    pub fn with_exec_target(mut self, exec_target: ExecTarget) -> Self {
        self.exec_target = exec_target;
        self
    }

    /// Test seam: the directory the custody scan treats as the sandbox base.
    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_sandbox_base(mut self, base: &Path) -> Self {
        self.sandbox_base = base.to_path_buf();
        self
    }

    async fn execute_with_cancel(
        &self,
        args: serde_json::Value,
        working_dir: &Path,
        cancel: &CancellationToken,
        max_output_bytes: usize,
        egress: EgressMode,
        env_passthrough: std::sync::Arc<[String]>,
    ) -> ToolResult {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let container = self.exec_target.container();
        let timeout = match container {
            Some(target) => container_command_timeout(&args, target.per_call_ceiling_secs),
            None => command_timeout(&args, self.timeout),
        };

        let command = command
            .strip_prefix("```bash\n")
            .or_else(|| command.strip_prefix("```sh\n"))
            .and_then(|c| c.strip_suffix("\n```"))
            .unwrap_or(command);
        // #1144: a container target skips the kill guard, so its unreadable verdict is asked first, for either target.
        // #1147: the credential guard also refuses a level it follows (`eval`, run wrappers) that the lexer cannot read.
        if let Some(refusal) = rsi_common::kill_guard::unreadable_refusal(command) {
            return ToolResult {
                success: false,
                output: String::new(),
                error_msg: Some(refusal.to_string()),
            };
        }
        // #3176: the kill guard and the custody guard protect an RSI worktree.
        // Inside a task container they are wrong (TB2 has git tasks and kills
        // processes it started), so they are skipped for a container target
        // only; the host path keeps the kill guard (a host `pkill` can reach
        // other sessions' processes). #3165: the custody scan applies only to a
        // command inside the RSI sandbox base, like the CLI provider hook.
        // #882, #6185: AGENTS.md hard rule 4: never print live cloud credentials
        // into the persisted transcript. Unlike the guards above this is not a
        // worktree guard: a container target's tool results are persisted the
        // same way, so it applies to the container too.
        let host_dir = container.is_none().then_some(working_dir);
        // #1270: a container's paths are not the host's, so its command's `xargs -a FILE` is not read on the host.
        let credential_refusal = match host_dir {
            Some(dir) => {
                rsi_common::credential_guard::credential_print_refusal_in(command, Some(dir))
            }
            None => rsi_common::credential_guard::credential_print_refusal(command),
        };
        if let Some(refusal) = credential_refusal {
            return ToolResult {
                success: false,
                output: String::new(),
                error_msg: Some(refusal.to_string()),
            };
        }
        // #6180 (c): the report repository is refused inside a container too,
        // by what the text names (the host's remotes are not the container's).
        if container.is_some()
            && let Some(refusal) =
                rsi_common::report_repo_guard::report_repo_refusal_in_container(command)
        {
            return ToolResult {
                success: false,
                output: String::new(),
                error_msg: Some(format!(
                    "{}: {refusal}",
                    custody_guard::REPORT_REPO_ERROR_CODE
                )),
            };
        }
        if container.is_none() {
            // #9517: the old harness's property is not this session's to reach.
            if let Some(refusal) =
                rsi_common::old_harness_guard::command_refusal(command, Some(working_dir))
            {
                return ToolResult {
                    success: false,
                    output: String::new(),
                    error_msg: Some(refusal),
                };
            }
            if let Some(refusal) =
                rsi_common::kill_guard::broad_kill_refusal_in(command, Some(working_dir))
            {
                return ToolResult {
                    success: false,
                    output: String::new(),
                    error_msg: Some(refusal.to_string()),
                };
            }
            if let Some(refusal) = rsi_common::load_guard::synthetic_load_refusal(command) {
                return ToolResult {
                    success: false,
                    output: String::new(),
                    error_msg: Some(refusal.to_string()),
                };
            }
            if let Some(refusal) = custody_guard::report_repo_refusal(command, working_dir).await {
                return ToolResult {
                    success: false,
                    output: String::new(),
                    error_msg: Some(format!(
                        "{}: {refusal}",
                        custody_guard::REPORT_REPO_ERROR_CODE
                    )),
                };
            }
            // S6 (#2256): refuse git commands that break AGENTS.md hard rules 1, 2
            // and 9 before anything in the command runs.
            let probe = custody_guard::Probe {
                session_id: self.session_id,
                invocation_id: self.invocation_id,
                working_dir,
                cancel,
                sandbox_base: &self.sandbox_base,
                disarm_refusal: std::sync::OnceLock::new(),
            };
            if let Some(refusal) = custody_guard::check_shell(command, &probe).await {
                return custody_guard::refused_result(refusal);
            }
        }

        let identity = ShellLaunchIdentity {
            session_id: self.session_id,
            invocation_id: self.invocation_id,
            execution_scratch: self.execution_scratch.clone(),
            transport: self.transport.clone(),
            egress,
            exec_target: self.exec_target.clone(),
            exec_marker: None,
            container_timeout_secs: container.map(|_| timeout.as_secs()),
            tty: false,
            env_passthrough,
            host_tool_fence: self.host_tool_fence.clone(),
        };
        // A container target runs in its own workdir, never the host path.
        let container_dir = container.map(|target| std::path::PathBuf::from(&target.workdir));
        let run_dir = container_dir.as_deref().unwrap_or(working_dir);
        let started = std::time::Instant::now();
        let mut cmd = match scoped_shell_command(command, run_dir, &identity) {
            Ok(command) => command,
            Err(error) => {
                return ToolResult {
                    success: false,
                    output: String::new(),
                    error_msg: Some(error),
                };
            }
        };

        let mut limits = CaptureLimits::session_tool();
        // The in-container `timeout` fires first; the client waits a grace longer.
        limits.execution_timeout = if container.is_some() {
            timeout + super::exec_target::CLIENT_TIMEOUT_GRACE
        } else {
            timeout
        };
        // #3168: a timeout still kills the group but keeps what it printed.
        limits.partial_on_timeout = true;
        let max_output_bytes = max_output_bytes.min(MAX_OUTPUT_BYTES);
        limits.max_stdout_bytes = max_output_bytes;
        limits.max_stderr_bytes = max_output_bytes;
        // #4029: a container target runs the docker client, which starts its `ssh://`
        // helper with `setsid`; the no-escape seccomp filter denies that and every call
        // failed as "permission denied ... docker API". Contain the client by group
        // only (as the bench runner does, #3890) and sweep any helper that left the
        // group once the capture ends (#3900). The host path keeps the filter.
        let sweep = container.map(|_| {
            limits.containment = ProcessContainment::Group;
            EscapeSweep::arm(cmd.as_std_mut())
        });
        let captured = capture_bounded(cmd, limits, cancel).await;
        if let Some(sweep) = sweep {
            let _ = tokio::task::spawn_blocking(move || sweep.sweep(None)).await;
        }
        match captured {
            Ok(output) => {
                let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
                if !output.stderr.is_empty() {
                    if !output.stdout.is_empty() {
                        combined.push_str("\n--- stderr ---\n");
                    }
                    combined.push_str(&String::from_utf8_lossy(&output.stderr));
                }
                // #7427: npm/Yarn registry auth values are redacted before the
                // model sees them (a recursive grep that reaches `.npmrc`). The
                // capture keeps each stream's head, so a value cut at the
                // limit still follows its key; the truncation below keeps
                // whole lines, so it never splits the marker from its key.
                let combined = redact_registry_credentials(&combined).into_owned();
                let combined = truncate_text(
                    &combined,
                    max_output_bytes,
                    output.stdout_truncated || output.stderr_truncated,
                )
                .content;
                // `timeout` exits 124 (TERM) or 137 (it had to KILL) at the limit.
                let container_timed_out = container.is_some()
                    && matches!(output.status.code(), Some(124 | 137))
                    && started.elapsed() + Duration::from_secs(1) >= timeout;
                let timed_out = output.timed_out || container_timed_out;
                ToolResult {
                    success: output.status.success(),
                    output: combined,
                    error_msg: if output.status.success() {
                        None
                    } else if timed_out {
                        Some(format!("Command timed out after {}s", timeout.as_secs()))
                    } else {
                        Some(format!("Exit code: {}", output.status.code().unwrap_or(-1)))
                    },
                }
            }
            // Not reached with `partial_on_timeout` unless the leader could not
            // be reaped; there is then no output to keep.
            Err(CaptureError::ExecutionTimedOut) => ToolResult {
                success: false,
                output: String::new(),
                error_msg: Some(format!("Command timed out after {}s", timeout.as_secs())),
            },
            Err(CaptureError::Cancelled) => ToolResult {
                success: false,
                output: String::new(),
                error_msg: Some("Command cancelled".to_string()),
            },
            Err(error) => ToolResult {
                success: false,
                output: String::new(),
                error_msg: Some(format!("Failed to execute command: {error}")),
            },
        }
    }
}

#[async_trait::async_trait]
impl HarnessTool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        if self.exec_target.is_container() {
            return "Execute a shell command inside the task container, in its working \
                    directory. Returns stdout and stderr. Commands are run with bash -c. \
                    Output capped at 1 MB. Default timeout is the container's per-call limit.";
        }
        "Execute a shell command in the working directory. Returns stdout and stderr. \
         Commands are run with bash -c. Default timeout 120 seconds; pass timeout_secs for \
         a longer run, up to 600 seconds, and use exec_command for anything longer. On a \
         timeout the process is killed and the output printed so far is returned. \
         Output capped at 1 MB."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","required":["command"],"properties":{"command":{"type":"string","description":"Shell command to execute"},"timeout_secs":{"type":"integer","description":"Timeout in seconds (default 120, maximum 600; use exec_command for longer runs)"}}}"#
    }

    async fn execute(&self, args: serde_json::Value, working_dir: &Path) -> ToolResult {
        let cancel = CancellationToken::new();
        self.execute_with_cancel(
            args,
            working_dir,
            &cancel,
            MAX_OUTPUT_BYTES,
            EgressMode::default(),
            std::sync::Arc::from([]),
        )
        .await
    }

    async fn execute_cancellable(
        &self,
        args: serde_json::Value,
        working_dir: &Path,
        cancel: &CancellationToken,
    ) -> ToolResult {
        self.execute_with_cancel(
            args,
            working_dir,
            cancel,
            MAX_OUTPUT_BYTES,
            EgressMode::default(),
            std::sync::Arc::from([]),
        )
        .await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &ToolContext,
    ) -> ToolResult {
        self.execute_with_cancel(
            args,
            &context.working_dir,
            &context.cancel,
            context.policy.max_output_bytes,
            context.policy.egress.mode,
            context.policy.env_passthrough.clone(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_shell_echo() {
        let tool = ShellTool::default();
        let result = tool
            .execute(
                serde_json::json!({"command": "echo hello"}),
                Path::new("/tmp"),
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
        assert_eq!(result.output.trim(), "hello");
    }

    /// #1227: a pattern kill is refused before any process starts.
    #[tokio::test]
    async fn shell_refuses_a_pattern_kill() {
        let tool = ShellTool::default();
        let result = tool
            .execute(
                serde_json::json!({"command": "echo start; killall rsi-1227-no-such-process"}),
                Path::new("/tmp"),
            )
            .await;
        assert!(!result.success);
        assert_eq!(
            result.error_msg.as_deref(),
            Some(rsi_common::kill_guard::BROAD_KILL_REFUSAL)
        );
        assert_eq!(result.output, "");
    }

    /// #7309: a busy-loop spinner is refused before any process starts.
    #[tokio::test]
    async fn shell_refuses_a_synthetic_cpu_load() {
        let tool = ShellTool::default();
        let result = tool
            .execute(
                serde_json::json!({"command": "(while :; do :; done) &"}),
                Path::new("/tmp"),
            )
            .await;
        assert!(!result.success);
        assert_eq!(
            result.error_msg.as_deref(),
            Some(rsi_common::load_guard::SYNTHETIC_LOAD_REFUSAL)
        );
        assert_eq!(result.output, "");
    }

    /// #882: a command printing live cloud credentials is refused before any
    /// process starts (synthetic command; nothing reaches a cloud CLI).
    #[tokio::test]
    async fn shell_refuses_a_credential_printing_command() {
        let tool = ShellTool::default();
        let result = tool
            .execute(
                serde_json::json!({
                    "command": "echo start && env AWS_PROFILE=example aws configure export-credentials"
                }),
                Path::new("/tmp"),
            )
            .await;
        assert!(!result.success);
        assert_eq!(
            result.error_msg.as_deref(),
            Some(rsi_common::credential_guard::CREDENTIAL_PRINT_REFUSAL)
        );
        assert_eq!(result.output, "");
    }

    /// S6 (#2256): custody refusals name the hard rule, run nothing and leave
    /// the repository exactly as it was.
    #[tokio::test]
    async fn shell_refuses_custody_git_commands_and_runs_nothing() {
        use super::custody_guard::test_support::{git, repo};
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("a.txt"), "dirty\n").unwrap();
        std::fs::write(dir.join("sentinel.txt"), "keep\n").unwrap();
        let head = git(dir, &["rev-parse", "HEAD"]);
        let tool = ShellTool::default().with_sandbox_base(dir);
        for (command, rule) in [
            ("echo ran > ran.txt && git stash", "hard rule 9"),
            ("git stash pop", "hard rule 9"),
            ("git stash push -u", "hard rule 9"),
            ("bash -c 'git stash'", "hard rule 9"),
            ("\"git\" 'stash'; touch ran.txt", "hard rule 9"),
            ("touch ran.txt; git checkout -b other", "hard rule 2"),
            ("git checkout main", "hard rule 2"),
            ("echo ran > ran.txt && git switch main", "hard rule 2"),
            ("git reset --hard HEAD; touch ran.txt", "hard rule 2"),
            ("git push --force origin main", "hard rule 1"),
            // a.txt is dirty: the probe refuses the discard itself.
            (
                "echo ran > ran.txt; git checkout -- a.txt",
                "hard rules 8 and 9",
            ),
            ("git clean -fd; touch ran.txt", "hard rules 8 and 9"),
            // #2290: b.txt is clean now, but the probe runs before the shell, so
            // a discard that shares the line with anything is refused.
            (
                "echo ran > ran.txt; git checkout -- b.txt",
                "hard rules 8 and 9",
            ),
            ("sleep 0.2; git restore b.txt", "hard rules 8 and 9"),
            // #2289: `env -C` moves the child, not the probe.
            ("env -C . git restore b.txt", "hard rules 8 and 9"),
            // #2287: aliases are refused, whatever they stand for.
            ("git -c 'alias.x=!git stash' x", "hard rules 1, 2 and 9"),
            (
                "touch ran.txt; git -c alias.co=checkout co main",
                "hard rules 1, 2 and 9",
            ),
            ("git config alias.x '!git stash'", "hard rules 1, 2 and 9"),
            // #2288: substitutions inside double quotes run too.
            ("printf '%s' \"$(git stash)\"", "hard rule 9"),
            ("echo \"`git checkout main`\"; touch ran.txt", "hard rule 2"),
        ] {
            let result = tool
                .execute(serde_json::json!({"command": command}), dir)
                .await;
            assert!(!result.success, "{command}");
            assert_eq!(result.output, "", "{command}");
            let message = result.error_msg.unwrap_or_default();
            assert!(
                message.starts_with("custody_git_refused: "),
                "{command}: {message}"
            );
            assert!(message.contains(rule), "{command}: {message}");
        }
        assert!(!dir.join("ran.txt").exists());
        assert_eq!(git(dir, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(dir, &["branch", "--show-current"]).trim(), "main");
        assert_eq!(git(dir, &["stash", "list"]), "");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "dirty\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("sentinel.txt")).unwrap(),
            "keep\n"
        );
    }

    /// #3165: the custody scan guards RSI worktrees only. A repository outside
    /// the sandbox base (a benchmark task's own repository, a scratch repo) may
    /// stash and reset; the same commands in a sandbox are refused.
    #[tokio::test]
    async fn shell_custody_scan_applies_only_inside_the_sandbox_base() {
        use super::custody_guard::test_support::{git, repo};
        let sandbox_base = tempfile::tempdir().unwrap();
        let sandbox = sandbox_base.path().join("session");
        std::fs::create_dir(&sandbox).unwrap();
        let scratch = repo();
        let dir = scratch.path();
        let tool = ShellTool::default().with_sandbox_base(sandbox_base.path());

        std::fs::write(dir.join("a.txt"), "dirty\n").unwrap();
        let result = tool
            .execute(serde_json::json!({"command": "git stash"}), dir)
            .await;
        assert!(result.success, "{:?} {}", result.error_msg, result.output);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert!(git(dir, &["stash", "list"]).contains("WIP"));
        let result = tool
            .execute(serde_json::json!({"command": "git stash pop"}), dir)
            .await;
        assert!(result.success, "{:?} {}", result.error_msg, result.output);
        let result = tool
            .execute(
                serde_json::json!({"command": "git checkout -b recovery && git reset --hard HEAD"}),
                dir,
            )
            .await;
        assert!(result.success, "{:?} {}", result.error_msg, result.output);
        assert_eq!(git(dir, &["branch", "--show-current"]).trim(), "recovery");

        // The same commands from a directory inside the base are refused, and so
        // is a command that names the base from outside it.
        for (command, cwd) in [
            ("git stash", sandbox.as_path()),
            ("git reset --hard", sandbox.as_path()),
            (&format!("git -C {} stash", sandbox.display()) as &str, dir),
        ] {
            let result = tool
                .execute(serde_json::json!({"command": command}), cwd)
                .await;
            assert!(!result.success, "{command}");
            let message = result.error_msg.unwrap_or_default();
            assert!(
                message.starts_with("custody_git_refused: "),
                "{command}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn shell_still_runs_allowed_git_commands() {
        use super::custody_guard::test_support::{git, repo};
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("new.txt"), "new\n").unwrap();
        let tool = ShellTool::default();
        let result = tool
            .execute(
                serde_json::json!({"command":
                    "git add new.txt && git -c commit.gpgsign=false commit -q -m added \
                     && git log --oneline | head -1 \
                     && echo 'git stash is only text' && git branch --show-current"}),
                dir,
            )
            .await;
        assert!(result.success, "{:?} {}", result.error_msg, result.output);
        assert!(result.output.contains("added"), "{}", result.output);
        assert!(result.output.contains("git stash is only text"));
        assert!(
            result.output.lines().any(|line| line == "main"),
            "{}",
            result.output
        );
        assert!(git(dir, &["log", "--oneline"]).contains("added"));

        // A discard is allowed on a clean path as the only command in the line
        // (#2290), including through `env` without `-C` and a quoted substitution.
        for command in [
            "git checkout -- a.txt",
            "env GIT_PAGER=cat git restore b.txt",
            "git -c core.pager=cat restore .",
            "echo \"$(git rev-parse --abbrev-ref HEAD)\"",
        ] {
            let result = tool
                .execute(serde_json::json!({"command": command}), dir)
                .await;
            assert!(
                result.success,
                "{command}: {:?} {}",
                result.error_msg, result.output
            );
        }
    }

    fn launch_args(egress: EgressMode) -> Vec<String> {
        let identity = ShellLaunchIdentity::host(None, None, None, egress);
        scoped_shell_command("echo hi", Path::new("/tmp"), &identity)
            .unwrap()
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn offline_egress_launches_the_shell_in_an_empty_network_namespace() {
        let offline = launch_args(EgressMode::Offline);
        let tail: Vec<&str> = offline
            .iter()
            .rev()
            .take(7)
            .rev()
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            [
                "--user",
                "--map-current-user",
                "--net",
                "--",
                "bash",
                "-c",
                "echo hi"
            ]
        );
        let unscoped = launch_args(EgressMode::DenyPrivate);
        assert_eq!(&unscoped[unscoped.len() - 2..], ["-c", "echo hi"]);
        assert!(!unscoped.iter().any(|arg| arg == "--net"));
    }

    fn offline_context(working_dir: &Path) -> ToolContext {
        ToolContext {
            session_id: None,
            working_dir: working_dir.to_path_buf(),
            cancel: CancellationToken::new(),
            event_sink: None,
            policy: super::super::ToolPolicy {
                egress: rsi_common::egress_policy::EgressPolicy::for_mode(EgressMode::Offline),
                ..super::super::ToolPolicy::default()
            },
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_fenced_harness_shell_on_a_socket_says_nothing_about_the_unreadable_bashrc() {
        use crate::worker_isolation::host_tools::tests::{
            fixture_fence, fixture_home, stderr_of_bash_on_a_socket,
        };
        if rsid_leaf::worker_fs_isolation::landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let fixture = fixture_home();
        let mut fenced = ShellLaunchIdentity::host(None, None, None, EgressMode::DenyPrivate);
        fenced.host_tool_fence = Some(fixture_fence(&fixture));
        let unfenced = ShellLaunchIdentity::host(None, None, None, EgressMode::DenyPrivate);
        let launch = |shell: &str, identity: &ShellLaunchIdentity| {
            temp_env::with_var("SHELL", Some(shell), || {
                scoped_shell_command(":", &fixture.sandbox, identity).unwrap()
            })
        };
        let sets_level = |command: &tokio::process::Command| {
            command.as_std().get_envs().any(|(name, _)| name == "SHLVL")
        };
        assert!(!sets_level(&launch("/bin/bash", &unfenced)));
        // Whatever the user's own shell is, the command runs in bash.
        let mut command = launch("/usr/bin/fish", &fenced);
        assert_eq!(stderr_of_bash_on_a_socket(&mut command, &fixture).await, "");
    }

    fn user_namespaces_available() -> bool {
        std::process::Command::new("unshare")
            .args(["--user", "--map-current-user", "--net", "true"])
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Positive on a host with unprivileged user namespaces (the shell sees
    /// only `lo`); on a host without them the same offline run must fail closed
    /// and never execute the command. Both branches assert, so the test never
    /// passes by returning early.
    #[tokio::test]
    async fn offline_shell_sees_only_the_loopback_interface_or_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let context = offline_context(dir.path());
        if user_namespaces_available() {
            let result = ShellTool::default()
                .execute_with_context(
                    serde_json::json!({"command": "tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' '"}),
                    &context,
                )
                .await;
            assert!(result.success, "{:?}", result.error_msg);
            assert_eq!(result.output.trim(), "lo");
        } else {
            let result = ShellTool::default()
                .execute_with_context(
                    serde_json::json!({"command": "touch ran-without-isolation"}),
                    &context,
                )
                .await;
            assert!(!result.success, "{result:?}");
            assert!(!dir.path().join("ran-without-isolation").exists());
        }
    }

    /// An unusable `unshare` (missing, or one that refuses to create the
    /// namespaces) must never fall back to running the command un-isolated.
    #[tokio::test]
    async fn offline_shell_fails_closed_when_the_namespace_cannot_be_created() {
        for program in ["/nonexistent/rsi-unshare", "false"] {
            OFFLINE_PROGRAM_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(program));
            let dir = tempfile::tempdir().unwrap();
            let result = ShellTool::default()
                .execute_with_context(
                    serde_json::json!({"command": "touch ran-without-isolation"}),
                    &offline_context(dir.path()),
                )
                .await;
            OFFLINE_PROGRAM_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
            assert!(!result.success, "{program}: {result:?}");
            let error = result.error_msg.unwrap_or_default();
            assert!(
                error.contains("Failed to execute command") || error.contains("Exit code"),
                "{program}: {error}"
            );
            assert!(
                !dir.path().join("ran-without-isolation").exists(),
                "{program}: the command ran outside the namespace"
            );
        }
    }

    #[tokio::test]
    async fn shell_context_policy_bounds_captured_output() {
        let context = ToolContext {
            session_id: None,
            working_dir: Path::new("/tmp").to_path_buf(),
            cancel: CancellationToken::new(),
            event_sink: None,
            policy: super::super::ToolPolicy {
                max_output_bytes: 80,
                ..super::super::ToolPolicy::default()
            },
        };
        let result = ShellTool::default()
            .execute_with_context(
                serde_json::json!({"command": "printf 'first line\\n'; printf '%0200d\\n' 0"}),
                &context,
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
        assert!(
            result
                .output
                .starts_with("first line\n[truncated: limit 80 bytes;")
        );
        assert!(result.output.len() <= 80);
    }

    #[tokio::test]
    async fn test_shell_exit_nonzero() {
        let tool = ShellTool::default();
        let result = tool
            .execute(serde_json::json!({"command": "exit 1"}), Path::new("/tmp"))
            .await;
        assert!(!result.success);
        assert!(result.error_msg.is_some());
        assert!(result.error_msg.unwrap().contains("Exit code: 1"));
    }

    #[tokio::test]
    async fn a_failing_command_keeps_its_stderr_beside_the_exit_status_1240() {
        let result = ShellTool::default()
            .execute(
                serde_json::json!({"command": "echo boom >&2; exit 3"}),
                Path::new("/tmp"),
            )
            .await;
        assert!(!result.success);
        assert!(result.output.contains("boom"), "{}", result.output);
        assert_eq!(result.error_msg.as_deref(), Some("Exit code: 3"));
    }

    #[tokio::test]
    async fn test_shell_timeout() {
        let tool = ShellTool {
            timeout: Duration::from_millis(100),
            session_id: None,
            invocation_id: None,
            execution_scratch: None,
            transport: None,
            exec_target: ExecTarget::Host,
            sandbox_base: rsi_common::boundary_mail_hook::sandbox_base(),
            host_tool_fence: None,
        };
        let result = tool
            .execute(
                serde_json::json!({"command": "sleep 10"}),
                Path::new("/tmp"),
            )
            .await;
        assert!(!result.success);
        let msg = result.error_msg.unwrap();
        assert!(msg.contains("timed out"), "unexpected msg: {msg}");
    }

    /// #3168: a model-requested `timeout_secs` above the old 120 s clamp is
    /// kept up to 600; the default stays 120 and the schema says so.
    #[test]
    fn command_timeout_keeps_values_up_to_the_documented_maximum() {
        let default = Duration::from_secs(120);
        let secs = |value: serde_json::Value| command_timeout(&value, default).as_secs();
        assert_eq!(secs(serde_json::json!({"timeout_secs": 300})), 300);
        assert_eq!(secs(serde_json::json!({"timeout_secs": 600})), 600);
        assert_eq!(secs(serde_json::json!({"timeout_secs": 601})), 600);
        assert_eq!(secs(serde_json::json!({"timeout_secs": 0})), 1);
        assert_eq!(secs(serde_json::json!({})), 120);
        let tool = ShellTool::default();
        assert!(tool.parameters_json().contains("maximum 600"));
        assert!(tool.parameters_json().contains("exec_command"));
        assert!(tool.description().contains("600"));
        assert!(tool.description().contains("exec_command"));
    }

    /// #3168: a command that prints and then outlives its timeout is killed and
    /// the model still sees what it printed.
    #[tokio::test]
    async fn shell_timeout_returns_the_output_printed_before_it() {
        let started = std::time::Instant::now();
        let result = ShellTool::default()
            .execute(
                serde_json::json!({
                    "command": "echo before-hang; echo err-before-hang >&2; sleep 30",
                    "timeout_secs": 1,
                }),
                Path::new("/tmp"),
            )
            .await;
        assert!(!result.success);
        assert_eq!(
            result.error_msg.as_deref(),
            Some("Command timed out after 1s")
        );
        assert!(result.output.contains("before-hang"), "{}", result.output);
        assert!(
            result.output.contains("err-before-hang"),
            "{}",
            result.output
        );
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[tokio::test]
    async fn test_shell_strips_markdown_fence() {
        let tool = ShellTool::default();
        let result = tool
            .execute(
                serde_json::json!({"command": "```bash\necho stripped\n```"}),
                Path::new("/tmp"),
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
        assert_eq!(result.output.trim(), "stripped");
    }

    #[tokio::test]
    async fn test_shell_env_scrubbing() {
        // The daemon's variable must not be visible to the subprocess.
        // SAFETY: the name is unique to this test (#190), so no concurrent
        // test reads or writes it.
        unsafe { std::env::set_var("SEED_SHELL_SCRUB_TEST_SECRET", "supersecret") };
        let tool = ShellTool::default();
        let result = tool
            .execute(
                serde_json::json!({"command": "echo ${SEED_SHELL_SCRUB_TEST_SECRET:-EMPTY}"}),
                Path::new("/tmp"),
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
        // Since env is scrubbed, the var should be unset → output is EMPTY
        assert_eq!(result.output.trim(), "EMPTY");
        // SAFETY: test cleanup; the name is unique to this test.
        unsafe { std::env::remove_var("SEED_SHELL_SCRUB_TEST_SECRET") };
    }

    #[tokio::test]
    async fn bound_shell_preserves_its_exact_ownership_stamps() {
        let session_id = uuid::Uuid::new_v4();
        let invocation_id = uuid::Uuid::new_v4();
        let tool = ShellTool::new(Some(session_id), Some(invocation_id), None);
        // #187: a directory this test owns. The process-global
        // `CARGO_TARGET_DIR` (or `<crate>/target` when it is unset) is not
        // guaranteed to exist, and another test of this process may change it.
        let cwd = tempfile::tempdir().unwrap();
        let result = tool
            .execute(
                serde_json::json!({
                    "command": format!(
                        "printf '%s\\n%s\\n%s' \"${{{}:-MISSING}}\" \"${{{}:-MISSING}}\" \"${{{}:-MISSING}}\"",
                        rsi_common::identity::ENV_SESSION_ID,
                        rsi_common::identity::ENV_MODEL_INVOCATION_ID,
                        rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
                    )
                }),
                cwd.path(),
            )
            .await;

        assert!(result.success, "{:?}", result.error_msg);
        assert_eq!(
            result.output,
            format!(
                "{session_id}\n{invocation_id}\n{}",
                rsi_common::identity::process_ownership_namespace()
            )
        );
    }

    #[tokio::test]
    async fn bound_shell_stamps_descriptor_target_and_tmpdir_after_env_clear() {
        let root = rsid_store::test_support::disk_backed_tempdir("scratch-");
        let scratch = SandboxExecutionScratch::prepare_for_test(root.path()).unwrap();
        let expected = format!(
            "{}|{}",
            scratch.target().display(),
            scratch.temp().display()
        );
        let tool = ShellTool::new(None, None, Some(scratch));
        let result = tool
            .execute(
                serde_json::json!({"command": "printf '%s|%s' \"$CARGO_TARGET_DIR\" \"$TMPDIR\""}),
                root.path(),
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
        assert_eq!(result.output, expected);
    }
    fn env_of(
        pairs: &[(&str, &str)],
        extra: &[&str],
        tty: bool,
    ) -> std::collections::BTreeMap<String, String> {
        let extra: Vec<String> = extra.iter().map(|name| (*name).to_string()).collect();
        let daemon_env: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        host_command_env(&extra, tty, &daemon_env)
            .into_iter()
            .collect()
    }

    /// #3169: every launch gets the non-interactive defaults, and `TERM` is
    /// `dumb` on pipes.
    #[test]
    fn host_env_overlays_non_interactive_defaults() {
        let env = env_of(&[("PATH", "/usr/bin"), ("TERM", "xterm-kitty")], &[], false);
        for (name, value) in [
            ("PAGER", "cat"),
            ("GIT_PAGER", "cat"),
            ("GH_PAGER", "cat"),
            ("NO_COLOR", "1"),
            ("LANG", "C.UTF-8"),
            ("LC_ALL", "C.UTF-8"),
            ("TERM", "dumb"),
        ] {
            assert_eq!(env.get(name).map(String::as_str), Some(value), "{name}");
        }
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        // On a PTY the daemon's TERM is not forced to dumb.
        let tty = env_of(&[("TERM", "xterm-256color")], &[], true);
        assert_eq!(tty.get("TERM").map(String::as_str), Some("xterm-256color"));
    }

    /// An operator's own value wins over a default, and a name outside the
    /// allowlist is dropped.
    #[test]
    fn host_env_keeps_set_values_and_drops_unlisted_names() {
        let env = env_of(
            &[
                ("LANG", "en_US.UTF-8"),
                ("JAVA_HOME", "/jdk"),
                ("CC", "gcc"),
            ],
            &[],
            false,
        );
        assert_eq!(env.get("LANG").map(String::as_str), Some("en_US.UTF-8"));
        assert!(!env.contains_key("JAVA_HOME"));
        assert!(!env.contains_key("CC"));
    }

    /// An extra allowlisted name passes; a credential-looking one never does,
    /// nor does a daemon variable.
    #[test]
    fn host_env_extra_names_pass_but_credentials_never() {
        let pairs = [
            ("JAVA_HOME", "/jdk"),
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("GITHUB_TOKEN", "t0ken"),
            ("OPENROUTER_API_KEY", "k3y"),
            ("DB_PASSWORD", "pw"),
            ("CLIENT_SECRET", "s3cret"),
            ("SEED_SESSION_TOKEN", "rsi"),
        ];
        let names = [
            "JAVA_HOME",
            "HTTPS_PROXY",
            "GITHUB_TOKEN",
            "OPENROUTER_API_KEY",
            "DB_PASSWORD",
            "CLIENT_SECRET",
            "SEED_SESSION_TOKEN",
        ];
        let env = env_of(&pairs, &names, false);
        assert_eq!(env.get("JAVA_HOME").map(String::as_str), Some("/jdk"));
        assert_eq!(
            env.get("HTTPS_PROXY").map(String::as_str),
            Some("http://proxy:3128")
        );
        for withheld in &names[2..] {
            assert!(!env.contains_key(*withheld), "{withheld} leaked");
        }
    }

    /// End to end through the real tool: the overlay reaches the command, and a
    /// process variable outside the allowlist is dropped until the policy lists
    /// it.
    #[tokio::test]
    async fn shell_command_sees_the_overlay_and_the_policy_allowlist() {
        // Scoped runners also launch compiled test binaries directly, without
        // Cargo's runtime environment. Own the fixture instead (#593).
        const LISTED: &str = "HARNESS_SHELL_POLICY_ALLOWLIST_TEST";
        const EXPECTED: &str = "policy-listed-value";
        temp_env::async_with_vars([(LISTED, Some(EXPECTED))], async {
            assert!(!SAFE_ENV_VARS.contains(&LISTED));
            let command = format!(
                "printf '%s|%s|%s|%s|%s|%s' \"$PAGER\" \"$GIT_PAGER\" \"$GH_PAGER\" \
             \"$NO_COLOR\" \"$TERM\" \"${{{LISTED}:-unset}}\""
            );
            let run = |env_passthrough: Vec<String>| {
                let context = ToolContext {
                    session_id: None,
                    working_dir: Path::new("/tmp").to_path_buf(),
                    cancel: CancellationToken::new(),
                    event_sink: None,
                    policy: super::super::ToolPolicy {
                        env_passthrough: env_passthrough.into(),
                        ..super::super::ToolPolicy::default()
                    },
                };
                let args = serde_json::json!({ "command": command });
                async move {
                    ShellTool::default()
                        .execute_with_context(args, &context)
                        .await
                }
            };
            let plain = run(Vec::new()).await;
            assert!(plain.success, "{:?}", plain.error_msg);
            assert_eq!(plain.output, "cat|cat|cat|1|dumb|unset");
            let listed = run(vec![LISTED.into()]).await;
            assert!(listed.success, "{:?}", listed.error_msg);
            assert_eq!(listed.output, format!("cat|cat|cat|1|dumb|{EXPECTED}"));
        })
        .await;
    }

    // #1642: shell repin delegates directly to revalidate_or_repin, refusing in-place drift, 0777 replacements, symlinks, and non-directories.
    #[test]
    fn repin_execution_scratch_delegates_and_refuses_drift_1642() {
        use std::os::unix::fs::PermissionsExt;

        let mode_of = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        let root = rsid_store::test_support::disk_backed_tempdir("scratch-1642-");
        let scratch = SandboxExecutionScratch::prepare_for_test(root.path()).unwrap();
        let temp = scratch.temp().to_path_buf();

        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let drift_err = repin_execution_scratch(&scratch).unwrap_err();
        assert!(
            drift_err.starts_with(&format!("{EXECUTION_SCRATCH_ERROR_CODE}:")),
            "{drift_err}"
        );
        assert!(drift_err.contains("mode is not 0700"), "{drift_err}");
        assert!(drift_err.contains("recovery:"), "{drift_err}");
        assert_eq!(mode_of(&temp), 0o755);

        std::fs::remove_dir_all(&temp).unwrap();
        std::fs::create_dir(&temp).unwrap();
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(repin_execution_scratch(&scratch).unwrap().is_some());
        assert_eq!(mode_of(&temp), 0o700);

        if rsi_common::identity::SESSION_TEMP_IS_EXTERNAL {
            std::fs::remove_dir_all(&temp).unwrap();
            std::fs::create_dir(&temp).unwrap();
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o777)).unwrap();
            let writable_err = repin_execution_scratch(&scratch).unwrap_err();
            assert!(
                writable_err.starts_with(&format!("{EXECUTION_SCRATCH_ERROR_CODE}:")),
                "{writable_err}"
            );
            assert!(writable_err.contains("recovery:"), "{writable_err}");
            assert_eq!(mode_of(&temp), 0o777);
        }

        let target = root.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&temp).unwrap();
        std::os::unix::fs::symlink(&target, &temp).unwrap();
        let link_err = repin_execution_scratch(&scratch).unwrap_err();
        assert!(
            link_err.starts_with(&format!("{EXECUTION_SCRATCH_ERROR_CODE}:")),
            "{link_err}"
        );
        assert!(link_err.contains(&temp.display().to_string()), "{link_err}");
        assert!(link_err.contains("recovery:"), "{link_err}");
        assert_eq!(mode_of(&target), 0o755);

        std::fs::remove_file(&temp).unwrap();
        std::fs::write(&temp, "not a dir").unwrap();
        let file_err = repin_execution_scratch(&scratch).unwrap_err();
        assert!(
            file_err.starts_with(&format!("{EXECUTION_SCRATCH_ERROR_CODE}:")),
            "{file_err}"
        );
        assert!(file_err.contains(&temp.display().to_string()), "{file_err}");
        assert!(file_err.contains("recovery:"), "{file_err}");

        if rsi_common::identity::SESSION_TEMP_IS_EXTERNAL {
            let _ = std::fs::remove_file(&temp);
        }
    }
}
