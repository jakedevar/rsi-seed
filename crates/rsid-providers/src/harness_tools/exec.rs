//! Scoped, resumable shell execution for Harness sessions.
//!
//! A process is returned before completion after `yield_time_ms`; a later
//! `write_stdin` call can either send input or poll the same scoped process.

use super::{
    HarnessTool, ToolContext, custody_guard,
    exec_pty::{self, PtyIo},
    shell::{ShellLaunchIdentity, scoped_shell_command},
};
use rsid_harness::tools::registry_stream::ExecStreamRedactor;
use rsid_harness::types::{ToolContentBlock, ToolResult};
use serde_json::{Value, json};
use std::process::Stdio;
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin},
    sync::{Mutex, mpsc},
};
use tokio_util::sync::CancellationToken;

#[async_trait::async_trait]
pub trait ProcessWakeController: Send + Sync {
    async fn arm(&self) -> Result<(), String>;
    async fn withdraw(&self);
}

const DEFAULT_EXEC_YIELD_MS: u64 = 10_000;
const MIN_YIELD_MS: u64 = 250;
const MAX_YIELD_MS: u64 = 30_000;
const DEFAULT_WRITE_YIELD_MS: u64 = 1_000;
const MAX_CONCURRENT_PROCESSES: usize = 8;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

fn clamped_yield_ms(value: Option<u64>, default: u64) -> u64 {
    value.unwrap_or(default).clamp(MIN_YIELD_MS, MAX_YIELD_MS)
}

fn output_limit(args: &Value, context: &ToolContext) -> usize {
    let policy_limit = u64::try_from(context.policy.max_output_bytes)
        .unwrap_or(u64::MAX)
        .max(1);
    let requested = args
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .map(|value| value.clamp(1, policy_limit))
        .unwrap_or(policy_limit);
    usize::try_from(requested)
        .unwrap_or(context.policy.max_output_bytes)
        .max(1)
}

fn typed_json(value: Value, is_error: bool) -> ToolResult {
    ToolResult::from_blocks(
        vec![ToolContentBlock::Text {
            text: value.to_string(),
        }],
        is_error,
    )
}

fn error_json(message: impl Into<String>, code: &str) -> ToolResult {
    typed_json(
        json!({
            "error": message.into(),
            "error_code": code,
        }),
        true,
    )
}

/// Name the real cause of a refused process start (#6154): only the
/// concurrency cap is `process_limit`.
fn start_error_code(error: &str) -> &'static str {
    if error.starts_with("tty_unavailable") {
        "tty_unavailable"
    } else if error.starts_with(super::shell::EXECUTION_SCRATCH_ERROR_CODE) {
        super::shell::EXECUTION_SCRATCH_ERROR_CODE
    } else if error.starts_with(PROCESS_LIMIT_PREFIX) || error == SESSION_IDS_EXHAUSTED {
        "process_limit"
    } else {
        "process_start_failed"
    }
}

/// #1147: the credential guard also refuses a level it follows that the lexer cannot read.
fn credential_refusal_code(refusal: &str) -> &'static str {
    if refusal == rsi_common::kill_guard::UNREADABLE_REFUSAL
        || refusal == rsi_common::kill_guard::BARE_EXEC_INPUT_REFUSAL
    {
        return "unreadable_command_refused";
    }
    "credential_print_refused"
}

const PROCESS_LIMIT_PREFIX: &str = "concurrent process limit";
const SESSION_IDS_EXHAUSTED: &str = "process session ids exhausted";

#[cfg(any(test, feature = "test-seam"))]
fn result_text(result: &ToolResult) -> String {
    rsid_harness::types::ChatMessage::tool_result("test-result", result.output.clone())
        .visible_tool_text()
}

#[derive(Debug)]
struct HeadTailBuffer {
    capacity: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted_bytes: usize,
    /// #6079: the session's transport bearer is redacted as bytes arrive,
    /// before the head/tail cut, so a cut can never split it into fragments
    /// that the result-level exact match (#4442) misses. #7427: npm/Yarn
    /// registry auth values are redacted the same way, for every launch.
    redactor: ExecStreamRedactor,
}

impl HeadTailBuffer {
    #[cfg(any(test, feature = "test-seam"))]
    fn new(capacity: usize) -> Self {
        Self::redacting(capacity, None)
    }

    fn redacting(capacity: usize, secret: Option<&str>) -> Self {
        Self {
            capacity: capacity.max(1),
            head: Vec::new(),
            tail: VecDeque::new(),
            omitted_bytes: 0,
            redactor: ExecStreamRedactor::new(secret),
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let safe = self.redactor.push(chunk);
        self.retain(&safe);
    }

    /// The stream closed: bytes held back because they could still begin the
    /// bearer can no longer complete it. A held prefix of 8 or more bytes is
    /// retained as the marker (#6205), a shorter one unchanged. A line held
    /// because it may hold a registry value is retained redacted (#7427).
    fn finish(&mut self) {
        let held = self.redactor.finish();
        self.retain(&held);
    }

    /// #6205 F2: the buffer as it reads once the command has exited, for a
    /// reader that has not reached EOF (a stray child still holds the pipe, or
    /// the bounded drain after a kill or timeout gave up on it). Held bytes are
    /// shown as [`finish`](Self::finish) would retain them, without ending the
    /// stream, so a later byte can still complete a whole-bearer match or a
    /// registry value. `None` when nothing is held: the buffer already reads
    /// settled.
    fn settled_view(&self) -> Option<Self> {
        let held = self.redactor.settled_pending()?;
        let mut view = Self {
            capacity: self.capacity,
            head: self.head.clone(),
            tail: self.tail.clone(),
            omitted_bytes: self.omitted_bytes,
            redactor: ExecStreamRedactor::default(),
        };
        view.retain(&held);
        Some(view)
    }

    fn retain(&mut self, chunk: &[u8]) {
        let head_capacity = self.capacity / 2;
        let remaining_head = head_capacity.saturating_sub(self.head.len());
        let (head_chunk, tail_chunk) = chunk
            .split_at_checked(remaining_head)
            .unwrap_or((chunk, &[]));
        self.head.extend_from_slice(head_chunk);

        // #6502: the tail is the last `tail_capacity` bytes of the old tail
        // followed by this chunk, and every byte dropped is counted, however
        // the stream was chunked. A chunk at least as long as the tail
        // replaces it outright.
        let tail_capacity = self.capacity.saturating_sub(head_capacity);
        if tail_chunk.len() >= tail_capacity {
            let dropped = self.tail.len() + tail_chunk.len() - tail_capacity;
            self.omitted_bytes = self.omitted_bytes.saturating_add(dropped);
            self.tail.clear();
            self.tail
                .extend(&tail_chunk[tail_chunk.len() - tail_capacity..]);
        } else {
            let excess = (self.tail.len() + tail_chunk.len()).saturating_sub(tail_capacity);
            self.omitted_bytes = self.omitted_bytes.saturating_add(excess);
            self.tail.drain(..excess);
            self.tail.extend(tail_chunk);
        }
    }

    fn render(&self) -> String {
        let mut retained = Vec::with_capacity(self.head.len() + self.tail.len());
        retained.extend_from_slice(&self.head);
        retained.extend(self.tail.iter().copied());
        if self.omitted_bytes == 0 {
            return String::from_utf8_lossy(&retained).into_owned();
        }
        let head = String::from_utf8_lossy(&self.head).into_owned();
        let tail = self
            .tail
            .iter()
            .copied()
            .collect::<Vec<u8>>()
            .lossy_string();
        format!(
            "{head}\n... [{} bytes omitted] ...\n{tail}",
            self.omitted_bytes
        )
    }
}

trait LossyString {
    fn lossy_string(self) -> String;
}

impl LossyString for Vec<u8> {
    fn lossy_string(self) -> String {
        String::from_utf8_lossy(&self).into_owned()
    }
}

#[derive(Debug)]
struct ProcessOutput {
    stdout: HeadTailBuffer,
    stderr: HeadTailBuffer,
}

impl ProcessOutput {
    /// The combined rendering. Once the command has exited (`settled`), bytes
    /// a still-open reader holds back are shown as end of stream would show
    /// them (#6205 F2), so no output is lost from the final render.
    fn render(&self, settled: bool) -> (String, usize, usize) {
        let stdout_view = settled.then(|| self.stdout.settled_view()).flatten();
        let stderr_view = settled.then(|| self.stderr.settled_view()).flatten();
        let stdout_buffer = stdout_view.as_ref().unwrap_or(&self.stdout);
        let stderr_buffer = stderr_view.as_ref().unwrap_or(&self.stderr);
        let rendered = Self::join(stdout_buffer.render(), stderr_buffer.render());
        (
            rendered,
            stdout_buffer.omitted_bytes,
            stderr_buffer.omitted_bytes,
        )
    }

    fn join(stdout: String, stderr: String) -> String {
        if stderr.is_empty() {
            stdout
        } else if stdout.is_empty() {
            format!("--- stderr ---\n{stderr}")
        } else {
            format!("{stdout}\n--- stderr ---\n{stderr}")
        }
    }
}

#[derive(Debug)]
struct ProcessState {
    output: Mutex<ProcessOutput>,
    stdin: Mutex<Option<ChildStdin>>,
    exit_code: AtomicU32,
    running: AtomicBool,
    terminated: AtomicBool,
    result_read: AtomicBool,
    pending_notice: AtomicBool,
    completion: Mutex<()>,
    /// The only signal target this process may ever receive. It is `Some`
    /// while the leader is unreaped (alive, or an exited zombie that still
    /// pins the PGID) and is taken *before* the leader is reaped, so a
    /// retained exited-but-unread handle can never signal a recycled PGID.
    group: std::sync::Mutex<Option<i32>>,
    /// #3176: for a container target, what kills this command's process tree
    /// inside the container. Killing the local docker client does not.
    remote_kill: std::sync::Mutex<Option<super::exec_target::RemoteKill>>,
    /// #3162: the command as the model wrote it, for the handle list.
    command: String,
    started: std::time::Instant,
    /// #3162: `Some` when the command runs on a pseudo-terminal; its input and
    /// hang-up then go through the terminal, not through `stdin`.
    pty: Option<PtyIo>,
}

impl ProcessState {
    #[cfg(any(test, feature = "test-seam"))]
    fn new(stdin: Option<ChildStdin>, stdout_capacity: usize, stderr_capacity: usize) -> Arc<Self> {
        Self::with_meta(
            stdin,
            None,
            String::new(),
            stdout_capacity,
            stderr_capacity,
            None,
        )
    }

    fn with_meta(
        stdin: Option<ChildStdin>,
        pty: Option<PtyIo>,
        command: String,
        stdout_capacity: usize,
        stderr_capacity: usize,
        bearer: Option<&str>,
    ) -> Arc<Self> {
        Arc::new(Self {
            command,
            started: std::time::Instant::now(),
            pty,
            output: Mutex::new(ProcessOutput {
                stdout: HeadTailBuffer::redacting(stdout_capacity, bearer),
                stderr: HeadTailBuffer::redacting(stderr_capacity, bearer),
            }),
            stdin: Mutex::new(stdin),
            exit_code: AtomicU32::new(u32::MAX),
            running: AtomicBool::new(true),
            terminated: AtomicBool::new(false),
            result_read: AtomicBool::new(false),
            pending_notice: AtomicBool::new(false),
            completion: Mutex::new(()),
            group: std::sync::Mutex::new(None),
            remote_kill: std::sync::Mutex::new(None),
        })
    }

    fn arm_remote_kill(&self, kill: super::exec_target::RemoteKill) {
        *self
            .remote_kill
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(kill);
    }

    /// Kill the command's tree inside its container, once. Called where the
    /// session is cancelled or terminated, never on a command's own exit.
    fn kill_remote(&self) {
        let kill = self
            .remote_kill
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(kill) = kill {
            kill.fire();
        }
    }

    fn disarm_remote_kill(&self) {
        self.remote_kill
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    fn arm_group(&self, pgid: i32) {
        *self
            .group
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pgid);
    }

    /// SIGKILL the group while the leader still pins it; a disarmed process
    /// holds no target and is never signalled.
    fn signal_group(&self) {
        self.signal_group_with(nix::sys::signal::Signal::SIGKILL);
    }

    /// Signal the group while the leader still pins it. Returns whether a
    /// target was still armed.
    fn signal_group_with(&self, signal: nix::sys::signal::Signal) -> bool {
        let group = self
            .group
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pgid) = *group else {
            return false;
        };
        let _ = rsid_core::process_control::signal_process_group(
            nix::unistd::Pid::from_raw(pgid),
            signal,
        );
        true
    }

    fn is_running(&self) -> bool {
        self.exit_code.load(Ordering::Acquire) == u32::MAX
    }

    /// Drop the signal target without signalling (nothing proves the PGID).
    #[cfg(target_os = "linux")]
    fn disarm_group(&self) {
        self.group
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    /// Kill the group, then drop the signal target. Must run before the
    /// leader is reaped: the unreaped leader is what proves the PGID is ours.
    fn kill_and_disarm_group(&self) {
        let mut group = self
            .group
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pgid) = group.take() else {
            return;
        };
        let _ = rsid_core::process_control::signal_process_group(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    fn claim_pending_notice(&self) -> bool {
        !self.result_read.load(Ordering::Acquire)
            && self
                .pending_notice
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    fn mark_read(&self) {
        self.result_read.store(true, Ordering::Release);
    }

    fn retire_pending_notice(&self) -> bool {
        self.pending_notice.swap(false, Ordering::AcqRel)
    }

    async fn mark_suppressed(&self) {
        let completion = self.completion.lock().await;
        self.mark_read();
        drop(completion);
    }

    async fn snapshot(&self) -> ProcessSnapshot {
        let output = self.output.lock().await;
        let exit_code = self.exit_code.load(Ordering::Acquire);
        let running = exit_code == u32::MAX;
        let (rendered, stdout_omitted_bytes, stderr_omitted_bytes) = output.render(!running);
        ProcessSnapshot {
            running,
            terminated: self.terminated.load(Ordering::Acquire),
            output: rendered,
            stdout_omitted_bytes,
            stderr_omitted_bytes,
            exit_code: (exit_code != u32::MAX).then_some(exit_code),
        }
    }
}

#[derive(Debug, Clone)]
struct ProcessSnapshot {
    running: bool,
    terminated: bool,
    output: String,
    stdout_omitted_bytes: usize,
    stderr_omitted_bytes: usize,
    exit_code: Option<u32>,
}

#[derive(Debug)]
struct ProcessHandle {
    terminate: CancellationToken,
    state: Arc<ProcessState>,
    monitor: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ProcessHandle {
    async fn mark_read_and_remove(self: Arc<Self>) -> Arc<Self> {
        {
            let completion = self.state.completion.lock().await;
            self.state.mark_read();
            drop(completion);
        }
        let monitor = self.monitor.lock().await.take();
        if let Some(monitor) = monitor {
            let _ = monitor.await;
        }
        self
    }

    fn signal_group(&self) {
        self.state.signal_group();
    }
}

#[derive(Debug)]
struct ProcessNotice {
    session_id: u32,
    exit_code: Option<u32>,
    state: Arc<ProcessState>,
}

/// A refused handle control (#3162), with the typed code the model sees.
#[derive(Debug)]
struct ControlError {
    code: &'static str,
    message: String,
}

const LIST_COMMAND_CHARS: usize = 200;

fn truncate_command(command: &str) -> String {
    let mut chars = command.chars();
    let head: String = chars.by_ref().take(LIST_COMMAND_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

pub struct ProcessRegistry {
    capacity: usize,
    next_session_id: AtomicU32,
    processes: Mutex<HashMap<u32, Arc<ProcessHandle>>>,
    notices_tx: mpsc::UnboundedSender<ProcessNotice>,
    notices_rx: Mutex<mpsc::UnboundedReceiver<ProcessNotice>>,
    wake_controller: std::sync::RwLock<Option<Arc<dyn ProcessWakeController>>>,
    turn_active: AtomicBool,
    pending_unread: AtomicUsize,
    wake_armed: AtomicBool,
    closed: AtomicBool,
    wake_lock: Arc<tokio::sync::Mutex<()>>,
}

impl ProcessRegistry {
    pub fn new(capacity: usize) -> Arc<Self> {
        let (notices_tx, notices_rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            capacity,
            next_session_id: AtomicU32::new(1),
            processes: Mutex::new(HashMap::new()),
            notices_tx,
            notices_rx: Mutex::new(notices_rx),
            wake_controller: std::sync::RwLock::new(None),
            turn_active: AtomicBool::new(false),
            pending_unread: AtomicUsize::new(0),
            wake_armed: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            wake_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub fn set_wake_controller(&self, controller: Arc<dyn ProcessWakeController>) {
        *self
            .wake_controller
            .write()
            .expect("Harness process wake controller lock") = Some(controller);
    }

    fn wake_controller(&self) -> Option<Arc<dyn ProcessWakeController>> {
        self.wake_controller
            .read()
            .expect("Harness process wake controller lock")
            .clone()
    }

    pub async fn begin_turn(&self) {
        self.turn_active.store(true, Ordering::Release);
        self.cancel_armed_wake().await;
    }

    pub fn end_turn(self: &Arc<Self>) {
        self.turn_active.store(false, Ordering::Release);
        self.arm_pending_wake();
    }

    fn arm_pending_wake(self: &Arc<Self>) {
        if self.pending_unread.load(Ordering::Acquire) == 0 || self.closed.load(Ordering::Acquire) {
            return;
        }
        let Some(controller) = self.wake_controller() else {
            return;
        };
        if self
            .wake_armed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let wake_lock = self.wake_lock.clone();
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = wake_lock.lock().await;
            if !registry.wake_armed.load(Ordering::Acquire) {
                return;
            }
            if let Err(error) = controller.arm().await {
                registry.wake_armed.store(false, Ordering::Release);
                tracing::warn!(%error, "Failed to arm background process wake");
            }
        });
    }

    async fn retire_pending(&self, state: &ProcessState) {
        if state.retire_pending_notice() {
            self.pending_unread.fetch_sub(1, Ordering::AcqRel);
        }
        self.withdraw_idle_wake().await;
    }

    async fn withdraw_idle_wake(&self) {
        if self.pending_unread.load(Ordering::Acquire) != 0 {
            return;
        }
        self.cancel_armed_wake().await;
    }

    async fn cancel_armed_wake(&self) {
        let Some(controller) = self.wake_controller() else {
            return;
        };
        let guard = self.wake_lock.lock().await;
        if self.wake_armed.swap(false, Ordering::AcqRel) {
            controller.withdraw().await;
        }
        drop(guard);
    }

    fn record_completion(self: &Arc<Self>) {
        if !self.turn_active.load(Ordering::Acquire) {
            self.arm_pending_wake();
        }
    }

    async fn start(
        self: &Arc<Self>,
        command: &str,
        working_dir: &Path,
        max_output_bytes: usize,
        external_cancel: &CancellationToken,
        identity: &ShellLaunchIdentity,
        output_secret: Option<&rsi_common::rpc::AgentTransportBearer>,
    ) -> Result<u32, String> {
        let mut processes = self.processes.lock().await;
        if processes.len() >= self.capacity {
            return Err(format!(
                "{PROCESS_LIMIT_PREFIX} ({}) reached; read or finish an existing session first, or free one with write_stdin action kill (action list shows the live ones)",
                self.capacity
            ));
        }
        let session_id = self
            .next_session_id
            .fetch_add(1, Ordering::AcqRel)
            .checked_add(1)
            .ok_or_else(|| SESSION_IDS_EXHAUSTED.to_string())?;
        // #3176: stamp a container command so a cancel can find its whole tree.
        let marker_identity;
        let remote_kill;
        let identity = match identity.exec_target.container() {
            Some(target) => {
                let marker = uuid::Uuid::new_v4();
                remote_kill = Some(super::exec_target::RemoteKill::new(
                    target,
                    marker,
                    identity.session_id,
                ));
                marker_identity = ShellLaunchIdentity {
                    exec_marker: Some(marker),
                    container_timeout_secs: None,
                    ..identity.clone()
                };
                &marker_identity
            }
            None => {
                remote_kill = None;
                identity
            }
        };
        // #7697: the PTY spawn cannot hand the ruleset to the exec helper, so a fenced command never gets a terminal.
        if identity.tty
            && identity.host_tool_fence.is_some()
            && identity.exec_target.container().is_none()
        {
            return Err(crate::worker_isolation::unconfinable(
                "exec_command tty is unavailable under worker_fs_isolation enforce; run the command without tty",
            ));
        }
        let mut scoped = scoped_shell_command(command, working_dir, identity)?;
        let stdout_capacity = max_output_bytes.max(1);
        let stderr_capacity = max_output_bytes.max(1);
        // #6205 F5: the session's bearer is redacted whether or not this launch
        // carries it (a container launch never does); a launch that carries it is
        // always redacted.
        let bearer = output_secret
            .or(identity
                .transport
                .as_ref()
                .map(|transport| &transport.token))
            .map(rsi_common::rpc::AgentTransportBearer::expose_for_transport);
        let terminate = CancellationToken::new();
        let external_cancel = external_cancel.clone();
        let notices_tx = self.notices_tx.clone();
        let process_registry = Arc::clone(self);
        let (state, monitor) = if identity.tty {
            // #3162: a real terminal. Output is the terminal's one stream.
            let launch = exec_pty::spawn(scoped.as_std())?;
            let replier = launch.io.cursor_replier();
            let pid = launch.pid;
            let state = ProcessState::with_meta(
                None,
                Some(launch.io),
                command.to_string(),
                stdout_capacity,
                stderr_capacity,
                bearer,
            );
            // The child is a session leader, so its group is its own pid.
            let pgid = nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid)))
                .map(|pgid| pgid.as_raw())
                .unwrap_or(pid);
            state.arm_group(pgid);
            if let Some(kill) = remote_kill {
                state.arm_remote_kill(kill);
            }
            let reader = spawn_pty_reader(launch.reader, replier, Arc::clone(&state));
            let monitor_state = Arc::clone(&state);
            let monitor_terminate = terminate.clone();
            let child = launch.child;
            let monitor = tokio::spawn(async move {
                supervise_pty_process(
                    child,
                    pid,
                    monitor_state,
                    monitor_terminate,
                    external_cancel,
                    notices_tx,
                    process_registry,
                    session_id,
                    vec![reader],
                )
                .await;
            });
            (state, monitor)
        } else {
            scoped
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            restore_default_interrupt_signals(&mut scoped);
            let mut child = scoped.spawn().map_err(|error| error.to_string())?;
            let pid = child
                .id()
                .ok_or_else(|| "spawned process did not expose a pid".to_string())?
                as i32;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "process stdout pipe was unavailable".to_string())?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| "process stderr pipe was unavailable".to_string())?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| "process stdin pipe was unavailable".to_string())?;
            let state = ProcessState::with_meta(
                Some(stdin),
                None,
                command.to_string(),
                stdout_capacity,
                stderr_capacity,
                bearer,
            );
            let pgid = nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid)))
                .map(|pgid| pgid.as_raw())
                .unwrap_or(pid);
            state.arm_group(pgid);
            if let Some(kill) = remote_kill {
                state.arm_remote_kill(kill);
            }
            let stdout_task = tokio::spawn(read_stream(stdout, Arc::clone(&state), true));
            let stderr_task = tokio::spawn(read_stream(stderr, Arc::clone(&state), false));
            let monitor_state = Arc::clone(&state);
            let monitor_terminate = terminate.clone();
            let monitor = tokio::spawn(async move {
                supervise_process(
                    child,
                    monitor_state,
                    monitor_terminate,
                    external_cancel,
                    notices_tx,
                    process_registry,
                    session_id,
                    vec![stdout_task, stderr_task],
                )
                .await;
            });
            (state, monitor)
        };
        let handle = Arc::new(ProcessHandle {
            terminate,
            state,
            monitor: Mutex::new(Some(monitor)),
        });
        processes.insert(session_id, Arc::clone(&handle));
        Ok(session_id)
    }

    async fn stop_handle(&self, handle: &ProcessHandle) {
        handle.state.mark_suppressed().await;
        self.retire_pending(&handle.state).await;
        // #9033: cancel the monitor before signalling the local client so a client exit cannot skip the in-container kill.
        handle.terminate.cancel();
        let monitor = handle.monitor.lock().await.take();
        if let Some(monitor) = monitor {
            let _ = monitor.await;
        }
        handle.state.kill_remote();
        handle.signal_group();
    }

    async fn terminate(&self, session_id: u32) -> bool {
        let handle = {
            let processes = self.processes.lock().await;
            match processes.get(&session_id) {
                Some(handle) => Arc::clone(handle),
                None => return false,
            }
        };
        self.stop_handle(&handle).await;
        true
    }

    async fn snapshot(&self, session_id: u32) -> Option<ProcessSnapshot> {
        let handle = {
            let processes = self.processes.lock().await;
            processes.get(&session_id).map(Arc::clone)?
        };
        Some(handle.state.snapshot().await)
    }

    async fn write(&self, session_id: u32, bytes: &[u8]) -> Result<(), String> {
        let handle = {
            let processes = self.processes.lock().await;
            processes.get(&session_id).map(Arc::clone)
        };
        let Some(handle) = handle else {
            return Err(format!("unknown process session id: {session_id}"));
        };
        if let Some(pty) = &handle.state.pty {
            return pty
                .write(bytes.to_vec())
                .await
                .map_err(|error| format!("{error} for process session {session_id}"));
        }
        let mut stdin = handle.state.stdin.lock().await;
        if let Some(stdin) = stdin.as_mut() {
            stdin
                .write_all(bytes)
                .await
                .map_err(|error| format!("failed to write process stdin: {error}"))
        } else {
            Err(format!("stdin is closed for process session {session_id}"))
        }
    }

    async fn handle(&self, session_id: u32) -> Result<Arc<ProcessHandle>, ControlError> {
        self.processes
            .lock()
            .await
            .get(&session_id)
            .map(Arc::clone)
            .ok_or_else(|| ControlError {
                code: "unknown_session",
                message: format!("unknown process session id: {session_id}"),
            })
    }

    /// #3162: interrupt the handle's foreground work. On a terminal that is
    /// `^C`, which the line discipline turns into `SIGINT` for the foreground
    /// process group; on pipes it is `SIGINT` to the command's process group.
    /// An exited handle is left for the next poll to read.
    async fn interrupt(&self, session_id: u32) -> Result<(), ControlError> {
        let handle = self.handle(session_id).await?;
        let state = &handle.state;
        if !state.is_running() {
            return Ok(());
        }
        if let Some(pty) = &state.pty {
            return pty
                .write(vec![exec_pty::CTRL_C])
                .await
                .map_err(|message| ControlError {
                    code: "interrupt_error",
                    message,
                });
        }
        if state.remote_kill.lock().is_ok_and(|kill| kill.is_some()) {
            return Err(ControlError {
                code: "interrupt_unsupported",
                message: "a pipe command in a container cannot be interrupted: start it with \
                          tty:true to send ^C, or kill it with write_stdin action kill"
                    .into(),
            });
        }
        state.signal_group_with(nix::sys::signal::Signal::SIGINT);
        Ok(())
    }

    /// #3162: end the handle's input. Pipes close the child's stdin; a terminal
    /// gets `^D`, which is EOF for a reader at the start of a line.
    async fn close_stdin(&self, session_id: u32) -> Result<(), ControlError> {
        let handle = self.handle(session_id).await?;
        let state = &handle.state;
        if !state.is_running() {
            return Ok(());
        }
        if let Some(pty) = &state.pty {
            return pty
                .write(vec![exec_pty::CTRL_D])
                .await
                .map_err(|message| ControlError {
                    code: "stdin_error",
                    message,
                });
        }
        let mut stdin = state.stdin.lock().await;
        if let Some(mut stdin) = stdin.take() {
            let _ = stdin.shutdown().await;
        }
        Ok(())
    }

    /// #3162: kill the handle's process tree and remove it, which frees its
    /// slot. Returns the final snapshot.
    async fn kill(&self, session_id: u32) -> Result<ProcessSnapshot, ControlError> {
        if !self.terminate(session_id).await {
            return Err(ControlError {
                code: "unknown_session",
                message: format!("unknown process session id: {session_id}"),
            });
        }
        self.take_read_result(session_id)
            .await
            .map_err(|message| ControlError {
                code: "unknown_session",
                message,
            })
    }

    /// #3162: the live handles, oldest first.
    async fn list(&self) -> Vec<Value> {
        let handles: Vec<(u32, Arc<ProcessHandle>)> = self
            .processes
            .lock()
            .await
            .iter()
            .map(|(id, handle)| (*id, Arc::clone(handle)))
            .collect();
        let mut handles = handles;
        handles.sort_by_key(|(id, _)| *id);
        handles
            .into_iter()
            .map(|(id, handle)| {
                let state = &handle.state;
                let exit_code = state.exit_code.load(Ordering::Acquire);
                json!({
                    "session_id": id,
                    "command": truncate_command(&state.command),
                    "running": exit_code == u32::MAX,
                    "tty": state.pty.is_some(),
                    "exit_code": (exit_code != u32::MAX).then_some(exit_code),
                    "running_seconds": state.started.elapsed().as_secs_f64(),
                })
            })
            .collect()
    }

    async fn take_read_result(&self, session_id: u32) -> Result<ProcessSnapshot, String> {
        let handle = {
            let mut processes = self.processes.lock().await;
            processes
                .remove(&session_id)
                .ok_or_else(|| format!("unknown process session id: {session_id}"))?
        };
        let handle = handle.mark_read_and_remove().await;
        // #9033: this drops the last handle, so a kill still armed would be unreachable at shutdown.
        handle.state.kill_remote();
        self.retire_pending(&handle.state).await;
        Ok(handle.state.snapshot().await)
    }

    pub async fn take_notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        let mut receiver = self.notices_rx.lock().await;
        while let Ok(notice) = receiver.try_recv() {
            let _completion = notice.state.completion.lock().await;
            if notice.state.result_read.load(Ordering::Acquire) {
                continue;
            }
            self.retire_pending(&notice.state).await;
            notices.push(format!(
                "Background command finished (session {}, exit code {}). Poll it with write_stdin before it is cleaned up at session end.",
                notice.session_id,
                notice.exit_code.unwrap_or(127)
            ));
        }
        notices
    }

    pub async fn shutdown_processes(&self) {
        self.closed.store(true, Ordering::Release);
        let handles: Vec<Arc<ProcessHandle>> = {
            let mut processes = self.processes.lock().await;
            let handles = processes.values().cloned().collect();
            processes.clear();
            handles
        };
        for handle in handles {
            self.stop_handle(&handle).await;
        }
    }

    #[cfg(all(any(test, feature = "test-seam"), unix))]
    pub async fn signal_group_for_test(&self, session_id: u32) -> bool {
        let handle = self.processes.lock().await.get(&session_id).cloned();
        let Some(handle) = handle else {
            return false;
        };
        handle.signal_group();
        true
    }

    #[cfg(all(any(test, feature = "test-seam"), unix))]
    pub async fn is_running_for_test(&self, session_id: u32) -> Option<bool> {
        let handle = self.processes.lock().await.get(&session_id).cloned()?;
        Some(handle.state.is_running())
    }
}

async fn read_stream<R: tokio::io::AsyncRead + Unpin>(
    mut stream: R,
    state: Arc<ProcessState>,
    stdout: bool,
) {
    let mut chunk = [0u8; 8192];
    loop {
        let read = stream.read(&mut chunk).await;
        match read {
            Ok(0) | Err(_) => break,
            Ok(size) => {
                let mut output = state.output.lock().await;
                if stdout {
                    output.stdout.push(&chunk[..size]);
                } else {
                    output.stderr.push(&chunk[..size]);
                }
            }
        }
    }
    let mut output = state.output.lock().await;
    if stdout {
        output.stdout.finish();
    } else {
        output.stderr.finish();
    }
}

/// Read the terminal on a blocking thread into the stdout buffer. A terminal
/// read fails with `EIO` once its last slave end closes; that is end of output.
fn spawn_pty_reader(
    mut reader: Box<dyn std::io::Read + Send>,
    mut replier: exec_pty::CursorReplier,
    state: Arc<ProcessState>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(size) => {
                    state.output.blocking_lock().stdout.push(&chunk[..size]);
                    replier.answer_blocking(&chunk[..size]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        state.output.blocking_lock().stdout.finish();
    })
}

/// What the supervisor learned about the leader's exit, and therefore what it
/// may still prove about the group's PGID.
#[derive(Debug)]
enum LeaderObservation {
    /// Linux: the leader exited and is an unreaped zombie (`WNOWAIT`), so it
    /// still pins the PGID. ONLY this outcome may SIGKILL the group.
    #[cfg(target_os = "linux")]
    ExitedPinned,
    /// Linux: the exit could not be observed (ECHILD: already reaped
    /// elsewhere, not our child, ...). Nothing pins the PGID, so the handle is
    /// disarmed and the group is never signalled.
    #[cfg(target_os = "linux")]
    ObservationFailed(nix::errno::Errno),
    /// Other platforms cannot observe an exit without reaping it: the leader
    /// was reaped and the handle disarmed in one critical section, with no
    /// group kill.
    #[cfg(not(target_os = "linux"))]
    Reaped(Option<Result<std::process::ExitStatus, std::io::Error>>),
}

#[cfg(target_os = "linux")]
fn waitid_leader_unreaped(pid: i32) -> Result<(), nix::errno::Errno> {
    use nix::sys::wait::{Id, WaitPidFlag, waitid};
    waitid(
        Id::Pid(nix::unistd::Pid::from_raw(pid)),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT,
    )
    .map(|_| ())
}

/// Classify one blocking observation; `EINTR` is retried, any other error is a
/// failed observation and never an exit.
#[cfg(target_os = "linux")]
fn observe_leader_exit_blocking(
    pid: i32,
    wait: impl Fn(i32) -> Result<(), nix::errno::Errno>,
) -> LeaderObservation {
    loop {
        match wait(pid) {
            Ok(()) => return LeaderObservation::ExitedPinned,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(errno) => return LeaderObservation::ObservationFailed(errno),
        }
    }
}

/// Block until the leader has exited WITHOUT reaping it (`WNOWAIT`): the
/// zombie leader keeps its PID, and so the group's PGID, reserved while the
/// caller signals the group.
#[cfg(target_os = "linux")]
async fn observe_leader_exit(child: &mut Child, _state: &ProcessState) -> LeaderObservation {
    let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) else {
        return LeaderObservation::ObservationFailed(nix::errno::Errno::ESRCH);
    };
    tokio::task::spawn_blocking(move || observe_leader_exit_blocking(pid, waitid_leader_unreaped))
        .await
        .unwrap_or(LeaderObservation::ObservationFailed(nix::errno::Errno::EIO))
}

#[cfg(not(target_os = "linux"))]
async fn observe_leader_exit(child: &mut Child, state: &ProcessState) -> LeaderObservation {
    loop {
        {
            // Reap and disarm under the group lock so no signal path can see
            // the reaped leader's PGID as still armed.
            let mut group = state
                .group
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match child.try_wait() {
                Ok(Some(status)) => {
                    group.take();
                    return LeaderObservation::Reaped(Some(Ok(status)));
                }
                Ok(None) => {}
                Err(error) => {
                    group.take();
                    return LeaderObservation::Reaped(Some(Err(error)));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Turn an observation into the leader's exit status, killing the group only
/// when the leader is proven to still pin it, and always disarming before the
/// reap.
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
async fn settle_observed_exit(
    observation: LeaderObservation,
    state: &ProcessState,
    child: &mut Child,
) -> Option<Result<std::process::ExitStatus, std::io::Error>> {
    match observation {
        #[cfg(target_os = "linux")]
        LeaderObservation::ExitedPinned => {
            state.kill_and_disarm_group();
            Some(child.wait().await)
        }
        #[cfg(target_os = "linux")]
        LeaderObservation::ObservationFailed(errno) => {
            tracing::warn!(%errno, "Background process exit unobservable; disarming without a group signal");
            state.disarm_group();
            tokio::time::timeout(Duration::from_secs(1), child.wait())
                .await
                .ok()
        }
        #[cfg(not(target_os = "linux"))]
        LeaderObservation::Reaped(status) => status,
    }
}

async fn supervise_process(
    mut child: Child,
    state: Arc<ProcessState>,
    terminate: CancellationToken,
    external_cancel: CancellationToken,
    notices_tx: mpsc::UnboundedSender<ProcessNotice>,
    process_registry: Arc<ProcessRegistry>,
    session_id: u32,
    readers: Vec<tokio::task::JoinHandle<()>>,
) {
    // Every branch kills the group and disarms the handle BEFORE the leader
    // is reaped, so no later archive/delete/interrupt/shutdown can signal a
    // PGID the daemon can no longer prove it owns.
    let status: Option<Result<std::process::ExitStatus, std::io::Error>> = tokio::select! {
        biased;
        _ = terminate.cancelled() => {
            state.kill_remote();
            state.kill_and_disarm_group();
            state.terminated.store(true, Ordering::Release);
            tokio::time::timeout(Duration::from_secs(1), child.wait())
                .await
                .ok()
        }
        _ = external_cancel.cancelled() => {
            state.kill_remote();
            state.kill_and_disarm_group();
            state.terminated.store(true, Ordering::Release);
            terminate.cancel();
            tokio::time::timeout(Duration::from_secs(1), child.wait())
                .await
                .ok()
        }
        observation = observe_leader_exit(&mut child, &state) => {
            let status = settle_observed_exit(observation, &state, &mut child).await;
            let exited_cleanly = status
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .is_some_and(|exit| exit.code().is_some());
            if terminate.is_cancelled() || external_cancel.is_cancelled() {
                state.kill_remote();
                state.terminated.store(true, Ordering::Release);
            } else if exited_cleanly {
                state.disarm_remote_kill();
            }
            status
        }
    };
    let exit_code = status
        .and_then(Result::ok)
        .and_then(|status| status.code())
        .map(|code| u32::try_from(code).unwrap_or(1));
    finish_supervision(
        exit_code,
        &state,
        notices_tx,
        process_registry,
        session_id,
        readers,
    )
    .await;
}

/// Record the exit, drain the output readers for a bounded time and queue the
/// completion notice. Shared by the pipe and the terminal supervisor.
async fn finish_supervision(
    exit_code: Option<u32>,
    state: &Arc<ProcessState>,
    notices_tx: mpsc::UnboundedSender<ProcessNotice>,
    process_registry: Arc<ProcessRegistry>,
    session_id: u32,
    readers: Vec<tokio::task::JoinHandle<()>>,
) {
    let exit_code = exit_code.unwrap_or(if state.terminated.load(Ordering::Acquire) {
        137
    } else {
        127
    });
    state.exit_code.store(exit_code, Ordering::Release);
    state.running.store(false, Ordering::Release);

    for reader in readers {
        if tokio::time::timeout(Duration::from_millis(250), reader)
            .await
            .is_err()
        {
            // The process group was already killed; abort only a reader that
            // failed to observe EOF within the bounded drain window.
            // The reader variable was moved into timeout above and cannot be
            // aborted here, so rely on pipe closure and task completion.
        }
    }
    if let Some(pty) = &state.pty {
        pty.release();
    }
    let completion = state.completion.lock().await;
    if state.claim_pending_notice() {
        process_registry
            .pending_unread
            .fetch_add(1, Ordering::AcqRel);
        let _ = notices_tx.send(ProcessNotice {
            session_id,
            exit_code: Some(exit_code),
            state: Arc::clone(state),
        });
        drop(completion);
        process_registry.record_completion();
        return;
    }
    drop(completion);
}

/// A pipe command must answer `interrupt` (SIGINT to its group). A daemon
/// launched from a non-interactive shell's background job, or from a job
/// runner, inherits SIGINT/SIGQUIT as ignored, and an ignored disposition
/// survives `exec`, so `sleep 30` would shrug off the interrupt (#3662). The
/// terminal path already starts from default dispositions (portable-pty).
#[cfg(unix)]
fn restore_default_interrupt_signals(command: &mut tokio::process::Command) {
    use nix::sys::signal::{SigHandler, Signal, signal};
    // SAFETY: `signal(2)` is async-signal-safe and the closure allocates nothing.
    unsafe {
        command.pre_exec(|| {
            for sig in [Signal::SIGINT, Signal::SIGQUIT] {
                signal(sig, SigHandler::SigDfl).map_err(std::io::Error::from)?;
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn restore_default_interrupt_signals(_command: &mut tokio::process::Command) {}

type PtyChild = Box<dyn portable_pty::Child + Send + Sync>;

/// Reap an already-dead (or dying) terminal child, waiting briefly for it.
async fn reap_pty_child(child: &mut PtyChild) -> Option<portable_pty::ExitStatus> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Linux: has the leader exited? Looks without reaping (`WNOWAIT`), so the
/// zombie leader keeps pinning the PGID while the caller signals the group.
#[cfg(target_os = "linux")]
fn pty_leader_exited(pid: i32) -> Result<bool, nix::errno::Errno> {
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
    waitid(
        Id::Pid(nix::unistd::Pid::from_raw(pid)),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
    )
    .map(|status| !matches!(status, WaitStatus::StillAlive))
}

/// Wait for a terminal leader to exit. As for pipes, the group is killed and
/// the handle disarmed before the leader is reaped.
#[cfg(target_os = "linux")]
async fn observe_pty_exit(
    child: &mut PtyChild,
    pid: i32,
    state: &ProcessState,
) -> Option<portable_pty::ExitStatus> {
    loop {
        match pty_leader_exited(pid) {
            Ok(true) => {
                state.kill_and_disarm_group();
                return reap_pty_child(child).await;
            }
            Ok(false) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(errno) => {
                tracing::warn!(%errno, "Terminal process exit unobservable; disarming without a group signal");
                state.disarm_group();
                return reap_pty_child(child).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(not(target_os = "linux"))]
async fn observe_pty_exit(
    child: &mut PtyChild,
    _pid: i32,
    state: &ProcessState,
) -> Option<portable_pty::ExitStatus> {
    loop {
        {
            let mut group = state
                .group
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match child.try_wait() {
                Ok(Some(status)) => {
                    group.take();
                    return Some(status);
                }
                Ok(None) => {}
                Err(_) => {
                    group.take();
                    return None;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervise_pty_process(
    mut child: PtyChild,
    pid: i32,
    state: Arc<ProcessState>,
    terminate: CancellationToken,
    external_cancel: CancellationToken,
    notices_tx: mpsc::UnboundedSender<ProcessNotice>,
    process_registry: Arc<ProcessRegistry>,
    session_id: u32,
    readers: Vec<tokio::task::JoinHandle<()>>,
) {
    let exit_code = tokio::select! {
        biased;
        _ = terminate.cancelled() => {
            state.kill_remote();
            state.kill_and_disarm_group();
            state.terminated.store(true, Ordering::Release);
            reap_pty_child(&mut child).await.map(|status| status.exit_code())
        }
        _ = external_cancel.cancelled() => {
            state.kill_remote();
            state.kill_and_disarm_group();
            state.terminated.store(true, Ordering::Release);
            terminate.cancel();
            reap_pty_child(&mut child).await.map(|status| status.exit_code())
        }
        status = observe_pty_exit(&mut child, pid, &state) => {
            let exited_cleanly = status
                .as_ref()
                .is_some_and(|exit| exit.signal().is_none());
            if terminate.is_cancelled() || external_cancel.is_cancelled() {
                state.kill_remote();
                state.terminated.store(true, Ordering::Release);
            } else if exited_cleanly {
                state.disarm_remote_kill();
            }
            status.map(|exit| exit.exit_code())
        }
    };
    finish_supervision(
        exit_code,
        &state,
        notices_tx,
        process_registry,
        session_id,
        readers,
    )
    .await;
}

fn snapshot_value(session_id: u32, snapshot: ProcessSnapshot, wall_time_ms: u64) -> Value {
    json!({
        "session_id": snapshot.running.then_some(session_id),
        "exit_code": snapshot.exit_code,
        "output": snapshot.output,
        "stdout_omitted_bytes": snapshot.stdout_omitted_bytes,
        "stderr_omitted_bytes": snapshot.stderr_omitted_bytes,
        "terminated": snapshot.terminated,
        "wall_time_seconds": wall_time_ms as f64 / 1000.0,
    })
}

async fn wait_snapshot(
    registry: &Arc<ProcessRegistry>,
    session_id: u32,
    yield_ms: u64,
    cancel: &CancellationToken,
) -> Result<ProcessSnapshot, String> {
    let started = tokio::time::Instant::now();
    loop {
        if cancel.is_cancelled() {
            registry.terminate(session_id).await;
            return Err("cancelled".into());
        }
        let Some(snapshot) = registry.snapshot(session_id).await else {
            return Err(format!("unknown process session id: {session_id}"));
        };
        if !snapshot.running || started.elapsed() >= Duration::from_millis(yield_ms) {
            return Ok(snapshot);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn requested_workdir(args: &Value, base: &Path) -> PathBuf {
    args.get("workdir")
        .and_then(Value::as_str)
        .map(|workdir| {
            let path = PathBuf::from(workdir);
            if path.is_absolute() {
                path
            } else {
                base.join(path)
            }
        })
        .unwrap_or_else(|| base.to_path_buf())
}

pub struct ExecCommandTool {
    registry: Arc<ProcessRegistry>,
    identity: ShellLaunchIdentity,
    /// #6205 F5: the session's transport bearer, redacted from this tool's
    /// output even when the launch does not carry it (a container target).
    output_secret: Option<rsi_common::rpc::AgentTransportBearer>,
    /// #3165: the custody scan guards only commands inside this base.
    sandbox_base: PathBuf,
}

impl ExecCommandTool {
    pub fn with_host_tool_fence(
        mut self,
        fence: Option<crate::worker_isolation::HostToolFence>,
    ) -> Self {
        self.identity.host_tool_fence = fence;
        self
    }

    pub fn with_transport(mut self, transport: Option<super::shell::AgentShellTransport>) -> Self {
        self.identity.transport = transport;
        self
    }

    /// #6205 F5: redact `secret` from output without passing it to the child.
    pub fn with_output_secret(
        mut self,
        secret: Option<rsi_common::rpc::AgentTransportBearer>,
    ) -> Self {
        self.output_secret = secret;
        self
    }

    pub fn new(
        registry: Arc<ProcessRegistry>,
        session_id: Option<uuid::Uuid>,
        invocation_id: Option<uuid::Uuid>,
        execution_scratch: Option<rsid_store::sandbox::execution_scratch::SandboxExecutionScratch>,
    ) -> Self {
        Self {
            registry,
            output_secret: None,
            identity: ShellLaunchIdentity::host(
                session_id,
                invocation_id,
                execution_scratch,
                rsi_common::egress_policy::EgressMode::default(),
            ),
            sandbox_base: rsi_common::boundary_mail_hook::sandbox_base(),
        }
    }

    /// Test seam: the directory the custody scan treats as the sandbox base.
    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_sandbox_base(mut self, base: &Path) -> Self {
        self.sandbox_base = base.to_path_buf();
        self
    }

    /// #3176: run this tool's commands in the container instead of on the host.
    pub fn with_exec_target(mut self, exec_target: rsi_common::exec_target::ExecTarget) -> Self {
        self.identity.exec_target = exec_target;
        self
    }
}

#[async_trait::async_trait]
impl HarnessTool for ExecCommandTool {
    fn name(&self) -> &str {
        "exec_command"
    }

    fn description(&self) -> &str {
        "Run a shell command and return output, or a session id for a still-running command. \
         Uses the same scrubbed, systemd-scoped environment as shell. By default the command \
         gets plain pipes (stdout and stderr stay separate). With tty:true it runs on a real \
         24x80 pseudo-terminal with TERM=xterm-256color, so isatty is true; use it for REPLs, \
         editors, confirmation prompts and curses programs. Its output is one stream and input \
         is echoed. A still-running command is controlled with write_stdin: send input, \
         interrupt (^C), close_stdin (EOF), kill, or list the live sessions. At most 8 \
         sessions are live; kill frees a slot."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","additionalProperties":false,"required":["cmd"],"properties":{"cmd":{"type":"string","description":"Shell command to execute"},"workdir":{"type":"string","description":"Working directory; defaults to the turn working directory"},"tty":{"type":"boolean","description":"Run on a real 24x80 pseudo-terminal (TERM=xterm-256color); output is one stream. Default false: plain pipes"},"yield_time_ms":{"type":"integer","description":"Wait before yielding; defaults to 10000 and is clamped to 250-30000"},"max_output_tokens":{"type":"integer","description":"Output byte budget; capped by session policy"}}}"#
    }

    fn execution_mode(&self) -> super::ToolExecutionMode {
        super::ToolExecutionMode::ParallelSafe
    }

    async fn execute(&self, args: Value, working_dir: &Path) -> ToolResult {
        let context = ToolContext {
            session_id: None,
            working_dir: working_dir.to_path_buf(),
            cancel: CancellationToken::new(),
            event_sink: None,
            policy: super::ToolPolicy::default(),
        };
        self.execute_with_context(args, &context).await
    }

    async fn execute_with_context(&self, args: Value, context: &ToolContext) -> ToolResult {
        let Some(command) = args.get("cmd").and_then(Value::as_str) else {
            return error_json("missing required argument: cmd", "missing_argument");
        };
        if command.trim().is_empty() {
            return error_json("cmd must not be empty", "invalid_argument");
        }
        // #1144: a container target skips the kill guard, so its unreadable verdict is asked first, for either target.
        // #1147: the credential guard also refuses a level it follows (`eval`, run wrappers) that the lexer cannot read.
        if let Some(refusal) = rsi_common::kill_guard::unreadable_refusal(command) {
            return error_json(refusal, "unreadable_command_refused");
        }
        // #3176: the kill and custody guards protect an RSI worktree; inside a
        // task container they are wrong, so only a container target skips them
        // and a relative `workdir` resolves inside the container.
        // #882, #6185: AGENTS.md hard rule 4: never print live cloud credentials
        // into the persisted transcript. Not a worktree guard, so it applies to a
        // container target too.
        let host_dir = match self.identity.exec_target.container() {
            Some(_) => None,
            None => Some(requested_workdir(&args, &context.working_dir)),
        };
        // #1270: a container's paths are not the host's, so its command's `xargs -a FILE` is not read on the host.
        let credential_refusal = match host_dir.as_deref() {
            Some(dir) => {
                rsi_common::credential_guard::credential_print_refusal_in(command, Some(dir))
            }
            None => rsi_common::credential_guard::credential_print_refusal(command),
        };
        if let Some(refusal) = credential_refusal {
            return error_json(refusal, credential_refusal_code(refusal));
        }
        // #6180 (c): the report repository is refused inside a container too,
        // by what the text names.
        let working_dir = match self.identity.exec_target.container() {
            Some(target) => {
                if let Some(refusal) =
                    rsi_common::report_repo_guard::report_repo_refusal_in_container(command)
                {
                    return error_json(refusal, custody_guard::REPORT_REPO_ERROR_CODE);
                }
                PathBuf::from(super::exec_target::resolve_container_workdir(
                    target,
                    args.get("workdir").and_then(Value::as_str),
                ))
            }
            None => {
                // #9517: the old harness's property is not this session's to reach.
                if let Some(refusal) =
                    rsi_common::old_harness_guard::command_refusal(command, host_dir.as_deref())
                {
                    return error_json(refusal, rsi_common::old_harness_guard::ERROR_CODE);
                }
                if let Some(refusal) =
                    rsi_common::kill_guard::broad_kill_refusal_in(command, host_dir.as_deref())
                {
                    return error_json(refusal, "broad_kill_refused");
                }
                if let Some(refusal) = rsi_common::load_guard::synthetic_load_refusal(command) {
                    return error_json(refusal, "synthetic_load_refused");
                }
                let working_dir = requested_workdir(&args, &context.working_dir);
                if let Some(refusal) =
                    custody_guard::report_repo_refusal(command, &working_dir).await
                {
                    return error_json(refusal, custody_guard::REPORT_REPO_ERROR_CODE);
                }
                // S6 (#2256): refuse git commands that break AGENTS.md hard
                // rules 1, 2 and 9 before anything in the command runs.
                let probe = custody_guard::Probe {
                    session_id: self.identity.session_id,
                    invocation_id: self.identity.invocation_id,
                    working_dir: &working_dir,
                    cancel: &context.cancel,
                    sandbox_base: &self.sandbox_base,
                    disarm_refusal: std::sync::OnceLock::new(),
                };
                if let Some(refusal) = custody_guard::check_shell(command, &probe).await {
                    return error_json(refusal.message(), custody_guard::ERROR_CODE);
                }
                working_dir
            }
        };
        let yield_ms = clamped_yield_ms(
            args.get("yield_time_ms").and_then(Value::as_u64),
            DEFAULT_EXEC_YIELD_MS,
        );
        let max_output_bytes = output_limit(&args, context);
        let identity = ShellLaunchIdentity {
            egress: context.policy.egress.mode,
            tty: args.get("tty").and_then(Value::as_bool).unwrap_or(false),
            env_passthrough: context.policy.env_passthrough.clone(),
            ..self.identity.clone()
        };
        let session_id = match self
            .registry
            .start(
                command,
                &working_dir,
                max_output_bytes,
                &context.cancel,
                &identity,
                self.output_secret.as_ref(),
            )
            .await
        {
            Ok(session_id) => session_id,
            Err(error) => {
                let code = start_error_code(&error);
                return error_json(error, code);
            }
        };
        let snapshot =
            match wait_snapshot(&self.registry, session_id, yield_ms, &context.cancel).await {
                Ok(snapshot) => snapshot,
                Err(error) if error == "cancelled" => {
                    return error_json(
                        json!({
                            "message": "process cancelled",
                            "session_id": session_id,
                        })
                        .to_string(),
                        "cancelled",
                    );
                }
                Err(error) => return error_json(error, "process_error"),
            };
        if snapshot.running {
            return typed_json(snapshot_value(session_id, snapshot, yield_ms), false);
        }
        let Ok(final_snapshot) = self.registry.take_read_result(session_id).await else {
            return error_json(
                format!("process disappeared before completion: {session_id}"),
                "process_error",
            );
        };
        let exit_code = final_snapshot.exit_code.unwrap_or(127);
        typed_json(
            snapshot_value(session_id, final_snapshot, yield_ms),
            exit_code != 0,
        )
    }
}

pub struct WriteStdinTool {
    registry: Arc<ProcessRegistry>,
}

impl WriteStdinTool {
    pub fn new(registry: Arc<ProcessRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait::async_trait]
impl HarnessTool for WriteStdinTool {
    fn name(&self) -> &str {
        "write_stdin"
    }

    fn description(&self) -> &str {
        "Control an exec_command session and return recent output. Default action write sends \
         chars (empty chars polls). interrupt sends ^C: on a tty:true session the terminal turns \
         it into SIGINT for the foreground process group, on a pipe session SIGINT goes to the \
         command's process group. close_stdin ends input (pipes: closes stdin; tty: sends ^D, \
         EOF at the start of a line). kill kills the whole command and frees its slot. list \
         shows every live session (id, command, running time) and needs no session_id."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","additionalProperties":false,"properties":{"session_id":{"type":"integer","description":"Identifier returned by exec_command; required except for action list"},"action":{"type":"string","enum":["write","interrupt","close_stdin","kill","list"],"description":"write (default): send chars or poll; interrupt: ^C / SIGINT; close_stdin: EOF; kill: kill the command and free its slot; list: live sessions"},"chars":{"type":"string","description":"Bytes to write; empty polls without writing"},"yield_time_ms":{"type":"integer","description":"Wait before yielding; defaults to 1000 and is clamped to 250-30000"},"max_output_tokens":{"type":"integer","description":"Output byte budget accepted for compatibility"}}}"#
    }

    fn execution_mode(&self) -> super::ToolExecutionMode {
        super::ToolExecutionMode::ParallelSafe
    }

    async fn execute(&self, args: Value, working_dir: &Path) -> ToolResult {
        let _ = working_dir;
        self.execute_with_context(
            args,
            &ToolContext {
                session_id: None,
                working_dir: PathBuf::new(),
                cancel: CancellationToken::new(),
                event_sink: None,
                policy: super::ToolPolicy::default(),
            },
        )
        .await
    }

    async fn execute_with_context(&self, args: Value, context: &ToolContext) -> ToolResult {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("write");
        if !matches!(
            action,
            "write" | "interrupt" | "close_stdin" | "kill" | "list"
        ) {
            return error_json(
                format!(
                    "unknown action: {action}; use write, interrupt, close_stdin, kill or list"
                ),
                "invalid_argument",
            );
        }
        if action == "list" {
            return typed_json(json!({"sessions": self.registry.list().await}), false);
        }
        let Some(session_id) = args.get("session_id").and_then(Value::as_u64) else {
            return error_json("missing required argument: session_id", "missing_argument");
        };
        let Ok(session_id) = u32::try_from(session_id) else {
            return error_json("session_id is out of range", "invalid_argument");
        };
        let input = args.get("chars").and_then(Value::as_str).unwrap_or("");
        if action != "write" && !input.is_empty() {
            return error_json(
                format!("chars is only valid with action write, not {action}"),
                "invalid_argument",
            );
        }
        let yield_ms = clamped_yield_ms(
            args.get("yield_time_ms").and_then(Value::as_u64),
            DEFAULT_WRITE_YIELD_MS,
        );
        match action {
            "interrupt" => {
                if let Err(error) = self.registry.interrupt(session_id).await {
                    return error_json(error.message, error.code);
                }
            }
            "close_stdin" => {
                if let Err(error) = self.registry.close_stdin(session_id).await {
                    return error_json(error.message, error.code);
                }
            }
            "kill" => {
                return match self.registry.kill(session_id).await {
                    Ok(snapshot) => typed_json(snapshot_value(session_id, snapshot, 0), false),
                    Err(error) => error_json(error.message, error.code),
                };
            }
            _ => {
                if !input.is_empty()
                    && let Err(error) = self.registry.write(session_id, input.as_bytes()).await
                {
                    return error_json(error, "stdin_error");
                }
            }
        }
        let snapshot =
            match wait_snapshot(&self.registry, session_id, yield_ms, &context.cancel).await {
                Ok(snapshot) => snapshot,
                Err(error) if error == "cancelled" => {
                    self.registry.terminate(session_id).await;
                    return error_json(
                        json!({
                            "message": "process cancelled",
                            "session_id": session_id,
                        })
                        .to_string(),
                        "cancelled",
                    );
                }
                Err(error) => return error_json(error, "unknown_session"),
            };
        if snapshot.running {
            return typed_json(snapshot_value(session_id, snapshot, yield_ms), false);
        }
        let Ok(final_snapshot) = self.registry.take_read_result(session_id).await else {
            return error_json(
                format!("process disappeared before completion: {session_id}"),
                "process_error",
            );
        };
        let exit_code = final_snapshot.exit_code.unwrap_or(127);
        typed_json(
            snapshot_value(session_id, final_snapshot, yield_ms),
            exit_code != 0,
        )
    }
}

pub fn default_process_registry() -> Arc<ProcessRegistry> {
    ProcessRegistry::new(MAX_CONCURRENT_PROCESSES)
}

/// Production-path drivers for lifecycle-level tests outside this module: they
/// go through the real `exec_command`/`write_stdin` tools and the registry's
/// real turn hooks, never a fake controller.
#[cfg(any(test, feature = "test-seam"))]
pub mod test_support {
    use super::*;

    fn context() -> ToolContext {
        ToolContext {
            session_id: None,
            working_dir: PathBuf::from("/tmp"),
            cancel: CancellationToken::new(),
            event_sink: None,
            policy: super::super::ToolPolicy {
                max_output_bytes: 4096,
                ..super::super::ToolPolicy::default()
            },
        }
    }

    pub async fn begin_turn(registry: &Arc<ProcessRegistry>) {
        registry.begin_turn().await;
    }

    pub fn end_turn(registry: &Arc<ProcessRegistry>) {
        registry.end_turn();
    }

    /// Start `cmd` with a short yield and return its still-running process id.
    pub async fn start_running(registry: &Arc<ProcessRegistry>, cmd: &str) -> u64 {
        let result = ExecCommandTool::new(Arc::clone(registry), None, None, None)
            .execute_with_context(json!({"cmd": cmd, "yield_time_ms": 250}), &context())
            .await;
        serde_json::from_str::<Value>(&result_text(&result)).expect("typed JSON result")
            ["session_id"]
            .as_u64()
            .expect("command still running after the yield")
    }

    /// Start a command that prints its leader pid (== its PGID, as the shell
    /// is its own group leader) first, then runs `rest`.
    pub async fn start_running_with_pgid(
        registry: &Arc<ProcessRegistry>,
        rest: &str,
    ) -> (u64, i32) {
        let result = ExecCommandTool::new(Arc::clone(registry), None, None, None)
            .execute_with_context(
                json!({"cmd": format!("echo $$; {rest}"), "yield_time_ms": 250}),
                &context(),
            )
            .await;
        let value = serde_json::from_str::<Value>(&result_text(&result)).expect("typed JSON");
        let process_id = value["session_id"].as_u64().expect("still running");
        let pgid = value["output"]
            .as_str()
            .and_then(|output| output.split_whitespace().next())
            .and_then(|pid| pid.parse::<i32>().ok())
            .expect("leader pid");
        (process_id, pgid)
    }

    /// Poll one process through `write_stdin`, which reads and consumes its result.
    pub async fn read_result(registry: &Arc<ProcessRegistry>, process_id: u64) -> bool {
        WriteStdinTool::new(Arc::clone(registry))
            .execute_with_context(
                json!({"session_id": process_id, "yield_time_ms": 1500}),
                &context(),
            )
            .await
            .success
    }

    pub async fn take_notices(registry: &Arc<ProcessRegistry>) -> Vec<String> {
        registry.take_notices().await
    }

    pub async fn has_process(registry: &Arc<ProcessRegistry>, process_id: u64) -> bool {
        registry
            .snapshot(u32::try_from(process_id).expect("process id"))
            .await
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsid_harness::tools::ToolPolicy;

    #[derive(Default)]
    struct CountingWakeController {
        arms: AtomicUsize,
        withdrawals: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ProcessWakeController for CountingWakeController {
        async fn arm(&self) -> Result<(), String> {
            self.arms.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        async fn withdraw(&self) {
            self.withdrawals.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[derive(Default)]
    struct GatedWakeController {
        entered: AtomicBool,
        arms: AtomicUsize,
        withdrawals: AtomicUsize,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl GatedWakeController {
        fn new(release: mpsc::Receiver<()>) -> Self {
            Self {
                release: Mutex::new(Some(release)),
                ..Self::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl ProcessWakeController for GatedWakeController {
        async fn arm(&self) -> Result<(), String> {
            self.entered.store(true, Ordering::Release);
            let mut release = self.release.lock().await;
            let Some(mut release) = release.take() else {
                return Err("wake test gate already consumed".to_string());
            };
            if release.recv().await.is_none() {
                return Err("wake test gate closed".to_string());
            }
            self.arms.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        async fn withdraw(&self) {
            self.withdrawals.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn complete_process(registry: &Arc<ProcessRegistry>, state: &Arc<ProcessState>) {
        assert!(state.claim_pending_notice());
        registry.pending_unread.fetch_add(1, Ordering::AcqRel);
        registry.record_completion();
    }

    fn send_process_notice(registry: &ProcessRegistry, state: Arc<ProcessState>) {
        registry
            .notices_tx
            .send(ProcessNotice {
                session_id: 1,
                exit_code: Some(0),
                state,
            })
            .expect("process notice channel");
    }

    fn context(cancel: CancellationToken, max_output_bytes: usize) -> ToolContext {
        ToolContext {
            session_id: None,
            working_dir: PathBuf::from("/tmp"),
            cancel,
            event_sink: None,
            policy: ToolPolicy {
                max_output_bytes,
                ..ToolPolicy::default()
            },
        }
    }

    fn json_value(result: &ToolResult) -> Value {
        serde_json::from_str(&result_text(result)).expect("typed JSON result")
    }

    #[test]
    fn head_tail_buffer_preserves_head_and_tail() {
        let mut buffer = HeadTailBuffer::new(10);
        let bytes: Vec<u8> = "0123456789".repeat(3).into_bytes();
        buffer.push(&bytes);
        let rendered = buffer.render();
        assert!(rendered.starts_with("01234\n"));
        assert!(rendered.contains("[20 bytes omitted]"));
        assert!(rendered.ends_with("56789"));
    }

    /// A synthetic 64-hex bearer, assembled from generated parts; never a real token.
    fn synthetic_bearer() -> String {
        [uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple()]
            .map(|part| part.to_string())
            .concat()
    }

    /// No 8-byte window of the bearer survives in `rendered`.
    fn assert_no_bearer_fragment(rendered: &str, bearer: &str, case: &str) {
        let leaked = bearer
            .as_bytes()
            .windows(8)
            .any(|window| rendered.as_bytes().windows(8).any(|seen| seen == window));
        assert!(!leaked, "{case}: rendered output kept a bearer fragment");
    }

    fn render_redacted(stream: &[u8], capacity: usize, bearer: &str, chunk: usize) -> String {
        let mut buffer = HeadTailBuffer::redacting(capacity, Some(bearer));
        for piece in stream.chunks(chunk) {
            buffer.push(piece);
        }
        buffer.finish();
        buffer.render()
    }

    #[test]
    fn head_tail_buffer_never_splits_the_bearer_across_its_cuts() {
        let bearer = synthetic_bearer();
        // Capacity 64: a 32-byte head and a 32-byte tail around the marker.
        let capacity = 64;
        let cases = [
            // The head ends 20 bytes into the bearer.
            (
                "head cut",
                format!("{}{bearer}{}", "x".repeat(12), "y".repeat(200)),
            ),
            // The tail starts 12 bytes before the bearer's end.
            (
                "tail cut",
                format!("{}{bearer}{}", "x".repeat(200), "y".repeat(20)),
            ),
            // The bearer lies wholly in the omitted middle.
            (
                "middle",
                format!("{}{bearer}{}", "x".repeat(100), "y".repeat(100)),
            ),
        ];
        for (case, stream) in &cases {
            for chunk in [1, 7, 8, 63, 64, 8192] {
                let rendered = render_redacted(stream.as_bytes(), capacity, &bearer, chunk);
                assert!(
                    rendered.contains("bytes omitted]"),
                    "{case}: no cut happened"
                );
                assert_no_bearer_fragment(&rendered, &bearer, case);
            }
        }
        // Every placement of the bearer against both cuts, in two chunkings.
        for offset in 0..=200 {
            let stream = format!("{}{bearer}{}", "x".repeat(offset), "y".repeat(200 - offset));
            for chunk in [5, 8192] {
                let rendered = render_redacted(stream.as_bytes(), capacity, &bearer, chunk);
                assert_no_bearer_fragment(&rendered, &bearer, &format!("offset {offset}"));
            }
        }
    }

    #[test]
    fn head_tail_buffer_withholds_an_open_bearer_prefix_until_it_resolves() {
        let bearer = synthetic_bearer();
        let mut buffer = HeadTailBuffer::redacting(4096, Some(&bearer));
        buffer.push(format!("token=\n{}", &bearer[..30]).as_bytes());
        // Still open: the prefix may complete, so no snapshot shows it.
        assert!(buffer.render() == "token=\n");
        // A non-hex tail, so no byte of it can begin the bearer.
        buffer.push(format!("{}\nzz", &bearer[30..]).as_bytes());
        assert!(buffer.render() == "token=\n[REDACTED]\nzz");

        // A prefix that never completes is the marker at end of stream (#6205).
        let mut buffer = HeadTailBuffer::redacting(4096, Some(&bearer));
        buffer.push(format!("partial:{}", &bearer[..12]).as_bytes());
        assert!(buffer.render() == "partial:");
        buffer.finish();
        assert!(buffer.render() == "partial:[REDACTED]");
    }

    /// #6205 F1: a stream that ends after the first 8, 20 or 63 bytes of the
    /// bearer (`head -c`, a killed writer) renders the marker and no fragment,
    /// also across the head/tail cut; 7 bytes are below the floor and render
    /// unchanged.
    #[test]
    fn head_tail_buffer_marks_a_bearer_truncated_at_end_of_stream() {
        let bearer = synthetic_bearer();
        for matching in [7, 8, 20, 63] {
            let partial = &bearer[..matching];
            let shown = if matching >= 8 { "[REDACTED]" } else { partial };
            for chunk in [1, 8, 8192] {
                let rendered =
                    render_redacted(format!("out:{partial}").as_bytes(), 4096, &bearer, chunk);
                assert!(
                    rendered == format!("out:{shown}"),
                    "{matching} matching bytes, chunk {chunk}"
                );
            }
            if matching < 8 {
                continue;
            }
            for offset in 0..=80 {
                let stream = format!("{}{partial}", "x".repeat(offset));
                for chunk in [5, 8192] {
                    let rendered = render_redacted(stream.as_bytes(), 64, &bearer, chunk);
                    assert_no_bearer_fragment(
                        &rendered,
                        &bearer,
                        &format!("{matching} matching bytes at offset {offset}"),
                    );
                }
            }
        }
    }

    /// #6205 F2: once the command has exited, a snapshot shows the bytes a
    /// still-open reader holds, as end of stream would (the marker for a
    /// bearer prefix of 8 or more bytes), without ending the stream: a later
    /// read still completes the whole-bearer match.
    #[tokio::test]
    async fn an_exited_snapshot_settles_held_bytes_without_ending_the_stream() {
        let bearer = synthetic_bearer();
        let state = ProcessState::with_meta(None, None, String::new(), 4096, 4096, Some(&bearer));
        state
            .output
            .lock()
            .await
            .stdout
            .push(format!("out:{}", &bearer[..20]).as_bytes());
        state
            .output
            .lock()
            .await
            .stderr
            .push(format!("err:{}", &bearer[..5]).as_bytes());
        assert!(state.snapshot().await.output == "out:\n--- stderr ---\nerr:");
        state.exit_code.store(0, Ordering::Release);
        let settled = state.snapshot().await;
        assert!(settled.output == format!("out:[REDACTED]\n--- stderr ---\nerr:{}", &bearer[..5]));
        state
            .output
            .lock()
            .await
            .stdout
            .push(format!("{}\nzz", &bearer[20..]).as_bytes());
        assert!(
            state.snapshot().await.output
                == format!("out:[REDACTED]\nzz\n--- stderr ---\nerr:{}", &bearer[..5])
        );
    }

    /// #6205 F1 and F2 end to end: a command that prints a truncated bearer
    /// and exits, one whose stdout a session-escaped child keeps open past the
    /// drain window, and one killed mid-run with that child, all end with the
    /// marker in the final output. The bearer is the tool's redaction secret
    /// only (#6205 F5), never the child's environment.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn exec_exit_and_kill_paths_mark_a_held_bearer_prefix() {
        let bearer = synthetic_bearer();
        let registry = default_process_registry();
        let exec = || {
            ExecCommandTool::new(Arc::clone(&registry), None, None, None)
                .with_output_secret(Some(bearer.as_str().into()))
        };
        let print = format!(
            "printf 'out:%s%s' '{}' '{}'",
            &bearer[..10],
            &bearer[10..20]
        );
        for (case, command) in [
            ("exit", print.clone()),
            ("stray reader", format!("{print}; setsid sleep 3 & exit 0")),
        ] {
            let result = exec()
                .execute_with_context(
                    json!({"cmd": command, "yield_time_ms": 5000}),
                    &context(CancellationToken::new(), 4096),
                )
                .await;
            let value = json_value(&result);
            assert!(value["exit_code"] == 0, "{case}: {value}");
            assert!(value["output"] == "out:[REDACTED]", "{case}: {value}");
        }

        let started = exec()
            .execute_with_context(
                json!({"cmd": format!("{print}; setsid sleep 3 & sleep 30"), "yield_time_ms": 500}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let started = json_value(&started);
        let id = started["session_id"].as_u64().expect("running");
        // Still running: the held prefix may complete, so it is not shown.
        assert!(started["output"] == "out:", "{started}");
        let killed = run_write(&registry, json!({"session_id": id, "action": "kill"})).await;
        assert!(killed["terminated"] == true, "{killed}");
        assert!(killed["output"] == "out:[REDACTED]", "{killed}");
        registry.shutdown_processes().await;
    }

    #[test]
    fn head_tail_buffer_redaction_leaves_ordinary_output_unchanged() {
        let ordinary = "line α\n0123456789abcdef\n".repeat(40);
        // #6502: a random bearer whose first bytes happen to match a hex run
        // in `ordinary` makes the redactor hold, then release, several bytes
        // at once. Cover those cases deterministically: each fixed bearer
        // shares a prefix shorter than MIN_FRAGMENT_BYTES with the output,
        // so nothing in it may be redacted, beside one random bearer.
        let mut bearers = ["0", "789", "9abcdef", "def", "cdef"]
            .map(|prefix| format!("{prefix}{}", "Z".repeat(56)))
            .to_vec();
        bearers.push(synthetic_bearer());
        for bearer in &bearers {
            for capacity in [10, 64, 4096] {
                let mut plain = HeadTailBuffer::new(capacity);
                plain.push(ordinary.as_bytes());
                for chunk in [1, 3, 8192] {
                    let rendered = render_redacted(ordinary.as_bytes(), capacity, bearer, chunk);
                    assert!(
                        rendered == plain.render(),
                        "bearer prefix {}, capacity {capacity}, chunk {chunk}",
                        &bearer[..bearer.find('Z').unwrap_or(0)]
                    );
                }
            }
            let mut whole = HeadTailBuffer::redacting(4096, Some(bearer));
            whole.push(ordinary.as_bytes());
            assert!(whole.render() == ordinary);
        }
    }

    /// #6502: the head/tail cut keeps the same bytes and the same omitted
    /// count however the stream is chunked, including a chunk longer than
    /// the free tail space while the tail is partly or wholly full.
    #[test]
    fn head_tail_buffer_cut_is_independent_of_chunking() {
        let stream: Vec<u8> = (0..200u8).map(|byte| b'!' + byte % 90).collect();
        for capacity in [1, 2, 10, 11, 64] {
            let mut whole = HeadTailBuffer::new(capacity);
            whole.push(&stream);
            let expected = whole.render();
            for sizes in [
                vec![7, 7],
                vec![1, 12, 1, 30],
                vec![3, 2, 9, 64, 1],
                vec![capacity, capacity + 1],
            ] {
                let mut chunked = HeadTailBuffer::new(capacity);
                let mut offset = 0;
                for size in sizes.iter().cycle() {
                    if offset == stream.len() {
                        break;
                    }
                    let end = (offset + size).min(stream.len());
                    chunked.push(&stream[offset..end]);
                    offset = end;
                }
                assert!(
                    chunked.omitted_bytes == whole.omitted_bytes,
                    "capacity {capacity}, sizes {sizes:?}"
                );
                assert!(
                    chunked.render() == expected,
                    "capacity {capacity}, sizes {sizes:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn exec_yields_then_write_stdin_reads_input_and_exit() {
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let write = WriteStdinTool::new(Arc::clone(&registry));
        let command = "printf 'ready\\n'; read line; printf 'got:%s\\n' \"$line\"; exit 7";
        let exec_result = exec
            .execute_with_context(
                json!({"cmd": command, "yield_time_ms": 250, "max_output_tokens": 4096}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let exec_value = json_value(&exec_result);
        let session_id = exec_value["session_id"].as_u64().expect("running session");
        assert_eq!(exec_value["output"].as_str().unwrap().trim(), "ready");

        let write_result = write
            .execute_with_context(
                json!({"session_id": session_id, "chars": "world\n", "yield_time_ms": 1000}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let write_value = json_value(&write_result);
        assert!(
            write_value["output"]
                .as_str()
                .unwrap()
                .contains("got:world")
        );
        assert!(write_value["session_id"].is_null());
        assert_eq!(write_value["exit_code"].as_u64(), Some(7));
        assert!(registry.take_notices().await.is_empty());

        registry.shutdown_processes().await;
    }

    #[tokio::test]
    async fn completion_notice_is_delivered_once_or_suppressed_after_read() {
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let write = WriteStdinTool::new(Arc::clone(&registry));
        let exec_result = exec
            .execute_with_context(
                json!({"cmd": "sleep 1; echo done", "yield_time_ms": 250}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let session_id = json_value(&exec_result)["session_id"]
            .as_u64()
            .expect("running session");
        assert_eq!(
            registry.take_notices().await,
            Vec::<String>::new(),
            "command has not completed yet"
        );
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let first = registry.take_notices().await;
        assert_eq!(first.len(), 1);
        assert!(registry.take_notices().await.is_empty());

        let poll_result = write
            .execute_with_context(
                json!({"session_id": session_id, "yield_time_ms": 1000}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        assert!(poll_result.success, "{:?}", poll_result.error_msg);
        assert!(registry.take_notices().await.is_empty());
        registry.shutdown_processes().await;

        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let write = WriteStdinTool::new(Arc::clone(&registry));
        let exec_result = exec
            .execute_with_context(
                json!({"cmd": "sleep 1; echo read-before-notice", "yield_time_ms": 250}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let session_id = json_value(&exec_result)["session_id"]
            .as_u64()
            .expect("running session");
        let poll_result = write
            .execute_with_context(
                json!({"session_id": session_id, "yield_time_ms": 1000}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        assert!(poll_result.success, "{:?}", poll_result.error_msg);
        assert!(registry.take_notices().await.is_empty());
        registry.shutdown_processes().await;
    }

    #[tokio::test]
    async fn cancel_and_session_end_reap_process_group() {
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let result = exec
            .execute_with_context(
                json!({"cmd": "sleep 30 & echo $$ $!; wait", "yield_time_ms": 250}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let value = json_value(&result);
        let session_id = value["session_id"].as_u64().expect("running session");
        let mut pids = value["output"]
            .as_str()
            .unwrap()
            .trim()
            .split_whitespace()
            .map(|pid| pid.parse::<i32>().expect("process pid"));
        let pid = pids.next().expect("bash pid");
        let child_pid = pids.next().expect("child pid");
        registry.terminate(u32::try_from(session_id).unwrap()).await;
        registry.shutdown_processes().await;
        assert!(pid_is_gone(pid).await);
        assert!(pid_is_gone(child_pid).await);
    }

    #[tokio::test]
    async fn exec_command_uses_the_scrubbed_shell_environment() {
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        // SAFETY: This test uniquely owns the variable name and removes it before returning.
        unsafe { std::env::set_var("SEED_EXEC_TEST_SECRET", "supersecret") };
        let result = exec
            .execute_with_context(
                json!({"cmd": "printf '%s' \"${SEED_EXEC_TEST_SECRET:-EMPTY}\"", "yield_time_ms": 30000}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        // SAFETY: Test cleanup; this test uniquely owns the variable name.
        unsafe { std::env::remove_var("SEED_EXEC_TEST_SECRET") };
        assert!(result.success, "{:?}", result.error_msg);
        assert_eq!(json_value(&result)["output"].as_str().unwrap(), "EMPTY");
    }

    /// S6 (#2256): a custody refusal is a typed error naming the hard rule, and
    /// nothing in the command starts.
    #[tokio::test]
    async fn exec_command_refuses_custody_git_commands_with_a_typed_error() {
        use super::super::custody_guard::test_support::{git, repo};
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("a.txt"), "dirty\n").unwrap();
        let head = git(dir, &["rev-parse", "HEAD"]);
        let registry = default_process_registry();
        let exec =
            ExecCommandTool::new(Arc::clone(&registry), None, None, None).with_sandbox_base(dir);
        for (cmd, rule) in [
            ("touch ran.txt && git stash", "hard rule 9"),
            ("git stash pop", "hard rule 9"),
            ("sh -c \"git stash push -u\"", "hard rule 9"),
            ("git checkout main; touch ran.txt", "hard rule 2"),
            ("git switch -c other", "hard rule 2"),
            ("git reset --hard HEAD~1", "hard rule 2"),
            ("git push -f origin main", "hard rule 1"),
            ("touch ran.txt; git restore .", "hard rules 8 and 9"),
            // #2290: b.txt is clean, but the probe runs before the shell starts.
            ("sleep 0.2; git restore b.txt", "hard rules 8 and 9"),
            // #2289: `env -C` moves the child, not the probe.
            ("env -C . git restore b.txt", "hard rules 8 and 9"),
            // #2287: aliases are refused.
            ("git -c 'alias.x=!git stash' x", "hard rules 1, 2 and 9"),
            // #2288: substitutions inside double quotes run too.
            ("printf '%s' \"$(git stash)\"", "hard rule 9"),
        ] {
            let result = exec
                .execute_with_context(
                    json!({"cmd": cmd, "workdir": dir, "yield_time_ms": 250}),
                    &context(CancellationToken::new(), 4096),
                )
                .await;
            assert!(!result.success, "{cmd}");
            let value = json_value(&result);
            assert_eq!(value["error_code"], "custody_git_refused", "{cmd}");
            let message = value["error"].as_str().unwrap_or_default();
            assert!(message.contains(rule), "{cmd}: {message}");
        }
        assert!(!dir.join("ran.txt").exists());
        assert_eq!(git(dir, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(dir, &["stash", "list"]), "");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "dirty\n"
        );
    }

    /// #3165: outside the sandbox base `git stash` runs; inside it is refused.
    #[tokio::test]
    async fn exec_command_custody_scan_applies_only_inside_the_sandbox_base() {
        use super::super::custody_guard::test_support::{git, repo};
        let sandbox_base = tempfile::tempdir().unwrap();
        let sandbox = sandbox_base.path().join("session");
        std::fs::create_dir(&sandbox).unwrap();
        let scratch = repo();
        let dir = scratch.path();
        std::fs::write(dir.join("a.txt"), "dirty\n").unwrap();
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .with_sandbox_base(sandbox_base.path());
        let result = exec
            .execute_with_context(
                json!({"cmd": "git stash", "workdir": dir, "yield_time_ms": 30000}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
        assert!(git(dir, &["stash", "list"]).contains("WIP"));
        let result = exec
            .execute_with_context(
                json!({"cmd": "git stash", "workdir": sandbox, "yield_time_ms": 250}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        assert!(!result.success);
        assert_eq!(json_value(&result)["error_code"], "custody_git_refused");
    }

    #[tokio::test]
    async fn exec_command_still_runs_allowed_git_commands() {
        use super::super::custody_guard::test_support::repo;
        let repo = repo();
        let dir = repo.path();
        std::fs::write(dir.join("a.txt"), "dirty\n").unwrap();
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let result = exec
            .execute_with_context(
                json!({
                    "cmd": "git status --short && echo 'git stash is only text'",
                    "workdir": dir,
                    "yield_time_ms": 30000
                }),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
        let output = json_value(&result)["output"].as_str().unwrap().to_owned();
        assert!(output.contains("a.txt"), "{output}");
        assert!(output.contains("git stash is only text"), "{output}");

        // The clean path b.txt may be discarded as the only command in the line.
        let result = exec
            .execute_with_context(
                json!({
                    "cmd": "git checkout -- b.txt",
                    "workdir": dir,
                    "yield_time_ms": 30000
                }),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
    }

    #[tokio::test]
    async fn session_end_reaps_running_process_group() {
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let result = exec
            .execute_with_context(
                json!({"cmd": "sleep 30 & echo $$ $!; wait", "yield_time_ms": 250}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let value = json_value(&result);
        let session_id = value["session_id"].as_u64().expect("running session");
        let mut pids = value["output"]
            .as_str()
            .unwrap()
            .trim()
            .split_whitespace()
            .map(|pid| pid.parse::<i32>().expect("process pid"));
        let pid = pids.next().expect("bash pid");
        let child_pid = pids.next().expect("child pid");
        registry.shutdown_processes().await;
        assert!(
            registry
                .snapshot(u32::try_from(session_id).unwrap())
                .await
                .is_none()
        );
        assert!(pid_is_gone(pid).await);
        assert!(pid_is_gone(child_pid).await);
    }

    #[tokio::test]
    async fn idle_process_wakes_coalesce_and_rearm_after_drain() {
        let registry = default_process_registry();
        let controller = Arc::new(CountingWakeController::default());
        registry.set_wake_controller(Arc::clone(&controller) as _);
        let first = ProcessState::new(None, 1, 1);
        let second = ProcessState::new(None, 1, 1);
        complete_process(&registry, &first);
        complete_process(&registry, &second);
        for _ in 0..100 {
            if controller.arms.load(Ordering::Acquire) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(controller.arms.load(Ordering::Acquire), 1);
        assert_eq!(controller.withdrawals.load(Ordering::Acquire), 0);

        send_process_notice(&registry, first);
        send_process_notice(&registry, second);
        let notices = registry.take_notices().await;
        assert_eq!(notices.len(), 2);
        for _ in 0..100 {
            if controller.withdrawals.load(Ordering::Acquire) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(controller.arms.load(Ordering::Acquire), 1);
        assert_eq!(controller.withdrawals.load(Ordering::Acquire), 1);

        let third = ProcessState::new(None, 1, 1);
        complete_process(&registry, &third);
        for _ in 0..100 {
            if controller.arms.load(Ordering::Acquire) == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        send_process_notice(&registry, third);
        assert_eq!(registry.take_notices().await.len(), 1);
        for _ in 0..100 {
            if controller.withdrawals.load(Ordering::Acquire) == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(controller.arms.load(Ordering::Acquire), 2);
        assert_eq!(controller.withdrawals.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn running_process_completion_defers_wake_until_turn_end() {
        let registry = default_process_registry();
        let controller = Arc::new(CountingWakeController::default());
        registry.set_wake_controller(Arc::clone(&controller) as _);
        registry.begin_turn().await;
        let state = ProcessState::new(None, 1, 1);
        complete_process(&registry, &state);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(controller.arms.load(Ordering::Acquire), 0);

        registry.end_turn();
        for _ in 0..100 {
            if controller.arms.load(Ordering::Acquire) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(controller.arms.load(Ordering::Acquire), 1);
        send_process_notice(&registry, state);
        assert_eq!(registry.take_notices().await.len(), 1);
        for _ in 0..100 {
            if controller.withdrawals.load(Ordering::Acquire) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(controller.withdrawals.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn starting_turn_after_idle_wake_withdraws_until_turn_end() {
        let registry = default_process_registry();
        let controller = Arc::new(CountingWakeController::default());
        registry.set_wake_controller(Arc::clone(&controller) as _);
        let state = ProcessState::new(None, 1, 1);
        complete_process(&registry, &state);
        for _ in 0..100 {
            if controller.arms.load(Ordering::Acquire) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(controller.arms.load(Ordering::Acquire), 1);
        assert_eq!(registry.pending_unread.load(Ordering::Acquire), 1);
        assert!(registry.wake_armed.load(Ordering::Acquire));

        registry.begin_turn().await;
        assert_eq!(controller.withdrawals.load(Ordering::Acquire), 1);
        registry.end_turn();
        for _ in 0..100 {
            if controller.arms.load(Ordering::Acquire) == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(controller.arms.load(Ordering::Acquire), 2);
        send_process_notice(&registry, state);
        assert_eq!(registry.take_notices().await.len(), 1);
        for _ in 0..100 {
            if controller.withdrawals.load(Ordering::Acquire) == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(controller.withdrawals.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn result_read_before_wake_dispatch_withdraws_the_pending_wake() {
        let registry = default_process_registry();
        let (release_tx, release_rx) = mpsc::channel(1);
        let controller = Arc::new(GatedWakeController::new(release_rx));
        registry.set_wake_controller(Arc::clone(&controller) as _);
        let state = ProcessState::new(None, 1, 1);
        complete_process(&registry, &state);
        for _ in 0..100 {
            if controller.entered.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(controller.entered.load(Ordering::Acquire));

        state.mark_read();
        let retire = registry.retire_pending(&state);
        release_tx.send(()).await.expect("wake test gate");
        retire.await;
        assert_eq!(controller.arms.load(Ordering::Acquire), 1);
        assert_eq!(controller.withdrawals.load(Ordering::Acquire), 1);
        assert!(!registry.wake_armed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn exited_leader_handle_is_disarmed_and_never_signalled_again() {
        use rsid_core::process_control::recorded_group_signals::sent_to;
        // Linux observes the exit unreaped (`WNOWAIT`) and kills the group once
        // while the zombie leader pins the PGID. Other platforms cannot observe
        // an exit without reaping, so they reap and disarm with no group kill
        // (`observe_leader_exit`): the PGID is never signalled at all.
        let observe_kills: usize = usize::from(cfg!(target_os = "linux"));
        let registry = default_process_registry();
        let (process_id, pgid) =
            test_support::start_running_with_pgid(&registry, "sleep 0.6; echo finished").await;
        let process_id_u32 = u32::try_from(process_id).unwrap();
        assert_eq!(sent_to(pgid), 0, "a live leader has not been signalled");

        // Natural exit: the group is killed once while the zombie leader pins
        // the PGID, the leader is reaped, and the handle becomes disarmed.
        for _ in 0..200 {
            if registry
                .snapshot(process_id_u32)
                .await
                .is_some_and(|snapshot| !snapshot.running)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let handle = registry
            .processes
            .lock()
            .await
            .get(&process_id_u32)
            .cloned()
            .expect("unread handle is retained");
        assert!(
            handle.state.group.lock().unwrap().is_none(),
            "an exited handle holds no signal target"
        );
        assert_eq!(
            sent_to(pgid),
            observe_kills,
            "exactly the observe-kill before the reap (Linux only)"
        );

        // Archive/delete/interrupt/shutdown all funnel into these calls.
        assert!(registry.terminate(process_id_u32).await);
        assert_eq!(
            sent_to(pgid),
            observe_kills,
            "terminate sends nothing to a disarmed handle"
        );
        handle.signal_group();
        registry.shutdown_processes().await;
        assert_eq!(
            sent_to(pgid),
            observe_kills,
            "shutdown sends nothing to a disarmed handle"
        );
    }

    #[tokio::test]
    async fn exited_leader_result_survives_the_disarm() {
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let write = WriteStdinTool::new(Arc::clone(&registry));
        let result = exec
            .execute_with_context(
                json!({"cmd": "sleep 0.5; echo kept-output", "yield_time_ms": 250}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let process_id = json_value(&result)["session_id"].as_u64().expect("running");
        tokio::time::sleep(Duration::from_millis(900)).await;
        let read = write
            .execute_with_context(
                json!({"session_id": process_id, "yield_time_ms": 500}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let value = json_value(&read);
        assert_eq!(value["exit_code"], 0);
        assert!(value["output"].as_str().unwrap().contains("kept-output"));
        registry.shutdown_processes().await;
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observation_errors_are_failures_never_an_observed_exit() {
        use nix::errno::Errno;
        let classify = |results: Vec<Result<(), Errno>>| {
            let results = std::sync::Mutex::new(results.into_iter());
            observe_leader_exit_blocking(1, |_| results.lock().unwrap().next().expect("scripted"))
        };
        assert!(matches!(
            classify(vec![Ok(())]),
            LeaderObservation::ExitedPinned
        ));
        assert!(matches!(
            classify(vec![Err(Errno::EINTR), Err(Errno::EINTR), Ok(())]),
            LeaderObservation::ExitedPinned
        ));
        for errno in [Errno::ECHILD, Errno::EINVAL, Errno::ESRCH, Errno::EPERM] {
            assert!(
                matches!(
                    classify(vec![Err(Errno::EINTR), Err(errno)]),
                    LeaderObservation::ObservationFailed(seen) if seen == errno
                ),
                "{errno} must not read as an exit"
            );
        }
        // The real waitid on a pid that is not our child is ECHILD.
        assert!(matches!(
            observe_leader_exit_blocking(1, waitid_leader_unreaped),
            LeaderObservation::ObservationFailed(Errno::ECHILD)
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn leader_reaped_elsewhere_is_disarmed_without_any_group_signal() {
        use rsid_core::process_control::recorded_group_signals::sent_to;
        let registry = default_process_registry();
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "echo hi-from-child"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn");
        let pid = child.id().expect("pid") as i32;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        let state = ProcessState::new(Some(stdin), 4096, 4096);
        state.arm_group(pid);
        let readers = vec![
            tokio::spawn(read_stream(stdout, Arc::clone(&state), true)),
            tokio::spawn(read_stream(stderr, Arc::clone(&state), false)),
        ];
        // Let the leader exit, then reap it behind the supervisor's back: the
        // PGID is no longer pinned and the observation sees ECHILD.
        tokio::time::sleep(Duration::from_millis(400)).await;
        nix::sys::wait::waitpid(nix::unistd::Pid::from_raw(pid), None).expect("external reap");

        supervise_process(
            child,
            Arc::clone(&state),
            CancellationToken::new(),
            CancellationToken::new(),
            registry.notices_tx.clone(),
            Arc::clone(&registry),
            7,
            readers,
        )
        .await;

        assert_eq!(
            sent_to(pid),
            0,
            "a failed observation never signals the group"
        );
        assert!(
            state.group.lock().unwrap().is_none(),
            "the handle is disarmed"
        );
        let snapshot = state.snapshot().await;
        assert!(!snapshot.running);
        assert!(snapshot.exit_code.is_some(), "an exit status is recorded");
        assert!(
            snapshot.output.contains("hi-from-child"),
            "{:?}",
            snapshot.output
        );
    }

    async fn pid_is_gone(pid: i32) -> bool {
        let mut reaped = false;
        for _ in 0..100 {
            if !rsid_ops::test_support::process_is_running(pid) {
                reaped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(reaped, "process {pid} remained after cancellation");
        reaped
    }

    #[tokio::test]
    async fn concurrent_processes_have_a_clear_cap() {
        let registry = ProcessRegistry::new(1);
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let first = exec
            .execute_with_context(
                json!({"cmd": "sleep 30", "yield_time_ms": 250}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        assert!(first.success, "{:?}", first.error_msg);
        let second = exec
            .execute_with_context(
                json!({"cmd": "sleep 30", "yield_time_ms": 250}),
                &context(CancellationToken::new(), 4096),
            )
            .await;
        let error = result_text(&second);
        assert!(
            error.contains("concurrent process limit (1) reached"),
            "{error}"
        );
        registry.shutdown_processes().await;
    }

    #[tokio::test]
    async fn exec_output_is_head_tail_capped_with_omitted_accounting() {
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None);
        let result = exec
            .execute_with_context(
                json!({"cmd": "printf HEAD; printf '0123456789%.0s' {1..30}; printf TAIL", "yield_time_ms": 30000, "max_output_tokens": 20}),
                &context(CancellationToken::new(), 20),
            )
            .await;
        let value = json_value(&result);
        let output = value["output"].as_str().unwrap();
        assert!(output.starts_with("HEAD01"), "{output}");
        assert!(output.contains("bytes omitted"), "{output}");
        assert!(output.ends_with("TAIL"), "{output}");
        assert!(value["stdout_omitted_bytes"].as_u64().unwrap() > 0);
    }

    /// #6154: a child job that rebuilds `target` and `.rsi-tmp` must not lock
    /// the shell out; a scratch swapped to a symlink is refused under its own
    /// code, naming the path and the recovery step, never as `process_limit`.
    #[tokio::test]
    async fn exec_survives_a_job_rebuilt_scratch_and_names_a_real_mismatch_6154() {
        use std::os::unix::fs::PermissionsExt;
        let base = rsi_common::identity::env_var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap().join("target"))
            .join("slice8-harness-exec-fixtures");
        std::fs::create_dir_all(&base).unwrap();
        let root = tempfile::Builder::new()
            .prefix("scratch-")
            .tempdir_in(base)
            .unwrap();
        let scratch =
            rsid_store::sandbox::execution_scratch::SandboxExecutionScratch::prepare_for_test(
                root.path(),
            )
            .unwrap();
        let temp = scratch.temp().to_path_buf();
        let target = scratch.target().to_path_buf();
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, Some(scratch));
        let run = |cmd: &str| {
            let args = json!({"cmd": cmd, "yield_time_ms": 10000});
            let exec = &exec;
            async move {
                json_value(
                    &exec
                        .execute_with_context(args, &context(CancellationToken::new(), 4096))
                        .await,
                )
            }
        };

        std::fs::remove_dir_all(&target).unwrap();
        std::fs::remove_dir_all(&temp).unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::create_dir(&temp).unwrap();
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..2 {
            let ran = run("printf '%s' \"$TMPDIR\"").await;
            assert_eq!(ran["exit_code"].as_i64(), Some(0), "{ran}");
            assert_eq!(
                ran["output"].as_str(),
                Some(temp.to_str().unwrap()),
                "{ran}"
            );
        }
        // #1642: verify the repaired session temp dir is strictly 0700 on disk, never left at 0755.
        assert_eq!(
            std::fs::symlink_metadata(&temp)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );

        let elsewhere = tempfile::tempdir_in(root.path().parent().unwrap()).unwrap();
        std::fs::remove_dir_all(&temp).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &temp).unwrap();
        let refused = run("echo never").await;
        assert_eq!(
            refused["error_code"], "execution_scratch_unavailable",
            "{refused}"
        );
        let message = refused["error"].as_str().unwrap();
        assert!(message.contains(temp.to_str().unwrap()), "{message}");
        assert!(message.contains("recovery:"), "{message}");
        if rsi_common::identity::SESSION_TEMP_IS_EXTERNAL {
            let _ = std::fs::remove_file(&temp);
        }
        registry.shutdown_processes().await;
    }

    /// #901: a Harness shell's TMPDIR (`<sandbox>/.rsi-tmp`) lies inside the
    /// sandbox worktree. A temporary directory it makes is no repository: Git
    /// discovery stops at the temp root, while the sandbox root is still found.
    #[tokio::test]
    async fn a_shell_temp_dir_is_no_repository_while_the_sandbox_is_901() {
        let base = rsi_common::identity::env_var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap().join("target"))
            .join("slice8-harness-exec-fixtures");
        std::fs::create_dir_all(&base).unwrap();
        let root = tempfile::Builder::new()
            .prefix("ceiling-")
            .tempdir_in(base)
            .unwrap();
        let sandbox = std::fs::canonicalize(root.path()).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&sandbox)
            .status()
            .unwrap();
        assert!(init.success());
        let scratch =
            rsid_store::sandbox::execution_scratch::SandboxExecutionScratch::prepare_for_test(
                &sandbox,
            )
            .unwrap();
        let temp = scratch.temp().to_path_buf();
        let registry = default_process_registry();
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, Some(scratch));
        let run = |cmd: String| {
            let args = json!({"cmd": cmd, "yield_time_ms": 10000});
            let exec = &exec;
            async move {
                json_value(
                    &exec
                        .execute_with_context(args, &context(CancellationToken::new(), 4096))
                        .await,
                )
            }
        };

        let ceiling = run("printf '%s' \"$GIT_CEILING_DIRECTORIES\"".into()).await;
        assert_eq!(
            ceiling["output"].as_str(),
            Some(temp.to_str().unwrap()),
            "{ceiling}"
        );
        let plain = run(
            "cd \"$(mktemp -d)\" && git rev-parse --show-toplevel 2>&1; printf ' exit=%s' $?"
                .into(),
        )
        .await;
        let output = plain["output"].as_str().unwrap();
        assert!(output.contains("not a git repository"), "{plain}");
        assert!(output.ends_with(" exit=128"), "{plain}");
        let found = run(format!(
            "cd '{}' && git rev-parse --show-toplevel",
            sandbox.display()
        ))
        .await;
        assert_eq!(found["exit_code"].as_i64(), Some(0), "{found}");
        assert_eq!(
            found["output"].as_str().map(str::trim),
            Some(sandbox.to_str().unwrap()),
            "{found}"
        );
        registry.shutdown_processes().await;
    }

    #[test]
    fn start_refusals_name_their_cause_6154() {
        assert_eq!(
            start_error_code("concurrent process limit (4) reached; ..."),
            "process_limit"
        );
        assert_eq!(start_error_code(SESSION_IDS_EXHAUSTED), "process_limit");
        assert_eq!(
            start_error_code("execution_scratch_unavailable: Execution scratch unavailable: x"),
            "execution_scratch_unavailable"
        );
        assert_eq!(
            start_error_code("tty_unavailable: no pty"),
            "tty_unavailable"
        );
        assert_eq!(
            start_error_code("No such file or directory (os error 2)"),
            "process_start_failed"
        );
    }

    async fn run_exec(registry: &Arc<ProcessRegistry>, args: Value) -> Value {
        let result = ExecCommandTool::new(Arc::clone(registry), None, None, None)
            .execute_with_context(args, &context(CancellationToken::new(), 4096))
            .await;
        json_value(&result)
    }

    async fn run_write(registry: &Arc<ProcessRegistry>, args: Value) -> Value {
        let result = WriteStdinTool::new(Arc::clone(registry))
            .execute_with_context(args, &context(CancellationToken::new(), 4096))
            .await;
        json_value(&result)
    }

    #[tokio::test]
    async fn tty_exec_runs_on_a_real_terminal_and_pipes_do_not() {
        // Relaunch this test as a native stdin probe, without a fixture build
        // or an interpreter. --nocapture leaves the child's stdin untouched.
        if rsi_common::identity::env_var_os("SEED_TEST_NATIVE_TTY_PROBE").is_some() {
            use std::io::IsTerminal;

            println!("stdin_is_terminal={}", std::io::stdin().is_terminal());
            return;
        }

        let registry = default_process_registry();
        let binary = std::env::current_exe().expect("test executable");
        let cmd = format!(
            "SEED_TEST_NATIVE_TTY_PROBE=1 {} --exact \
             harness_tools::exec::tests::tty_exec_runs_on_a_real_terminal_and_pipes_do_not \
             --nocapture",
            rsi_common::spill::shell_quote(binary.to_str().expect("UTF-8 test executable path"))
        );
        let tty = run_exec(
            &registry,
            json!({"cmd": cmd, "tty": true, "yield_time_ms": 5000}),
        )
        .await;
        assert!(
            tty["output"]
                .as_str()
                .unwrap()
                .contains("stdin_is_terminal=true"),
            "{tty}"
        );
        assert_eq!(tty["exit_code"].as_u64(), Some(0));
        let pipes = run_exec(&registry, json!({"cmd": cmd, "yield_time_ms": 5000})).await;
        assert!(
            pipes["output"]
                .as_str()
                .unwrap()
                .contains("stdin_is_terminal=false"),
            "{pipes}"
        );
        assert_eq!(pipes["exit_code"].as_u64(), Some(0));

        let term = run_exec(
            &registry,
            json!({"cmd": "echo term=$TERM; stty size", "tty": true, "yield_time_ms": 5000}),
        )
        .await;
        let output = term["output"].as_str().unwrap();
        assert!(output.contains("term=xterm-256color"), "{output}");
        assert!(output.contains("24 80"), "{output}");
        registry.shutdown_processes().await;
    }

    #[tokio::test]
    async fn tty_exec_answers_the_cursor_position_query() {
        let registry = default_process_registry();
        let done = run_exec(
            &registry,
            json!({
                "cmd": "printf '\\033[6n'; IFS= read -rs -t 10 -d R reply; echo \"reply=${reply#*[}\"",
                "tty": true,
                "yield_time_ms": 8000
            }),
        )
        .await;
        assert!(
            done["output"].as_str().unwrap().contains("reply=1;1"),
            "{done}"
        );
        assert_eq!(done["exit_code"].as_u64(), Some(0), "{done}");
        registry.shutdown_processes().await;
    }

    #[tokio::test]
    async fn tty_interactive_read_round_trips_through_write_stdin() {
        let registry = default_process_registry();
        let started = run_exec(
            &registry,
            json!({"cmd": "printf 'name? '; read n; echo hello:$n", "tty": true, "yield_time_ms": 400}),
        )
        .await;
        let id = started["session_id"]
            .as_u64()
            .expect("still waiting for input");
        assert!(
            started["output"].as_str().unwrap().contains("name?"),
            "{started}"
        );
        let done = run_write(
            &registry,
            json!({"session_id": id, "chars": "bob\n", "yield_time_ms": 5000}),
        )
        .await;
        assert!(
            done["output"].as_str().unwrap().contains("hello:bob"),
            "{done}"
        );
        assert!(done["session_id"].is_null(), "{done}");
        assert_eq!(done["exit_code"].as_u64(), Some(0));
        registry.shutdown_processes().await;
    }

    #[tokio::test]
    async fn interrupting_a_sleep_handle_frees_its_slot() {
        for tty in [true, false] {
            let registry = ProcessRegistry::new(1);
            let started = run_exec(
                &registry,
                json!({"cmd": "sleep 30", "tty": tty, "yield_time_ms": 400}),
            )
            .await;
            let id = started["session_id"].as_u64().expect("sleep is running");
            let refused =
                run_exec(&registry, json!({"cmd": "echo no", "yield_time_ms": 250})).await;
            assert_eq!(
                refused["error_code"], "process_limit",
                "tty={tty}: {refused}"
            );

            let interrupted = run_write(
                &registry,
                json!({"session_id": id, "action": "interrupt", "yield_time_ms": 10000}),
            )
            .await;
            assert!(
                interrupted["session_id"].is_null(),
                "tty={tty}: {interrupted}"
            );
            assert_ne!(interrupted["exit_code"].as_u64(), Some(0), "tty={tty}");
            assert!(
                interrupted["exit_code"].as_u64().is_some(),
                "tty={tty}: {interrupted}"
            );

            let next = run_exec(
                &registry,
                json!({"cmd": "echo freed", "yield_time_ms": 5000}),
            )
            .await;
            assert!(
                next["output"].as_str().unwrap().contains("freed"),
                "tty={tty}: {next}"
            );
            registry.shutdown_processes().await;
        }
    }

    #[tokio::test]
    async fn kill_frees_the_slot_and_list_names_the_live_handles() {
        let registry = ProcessRegistry::new(2);
        let started = run_exec(
            &registry,
            json!({"cmd": "trap '' INT; echo ready; sleep 30", "tty": true, "yield_time_ms": 400}),
        )
        .await;
        let id = started["session_id"].as_u64().expect("running");
        // The interrupt must land after the trap is installed: wait (bounded) for the marker.
        let mut seen = started["output"].as_str().unwrap().to_owned();
        for _ in 0..40 {
            if seen.contains("ready") {
                break;
            }
            let polled =
                run_write(&registry, json!({"session_id": id, "yield_time_ms": 250})).await;
            seen.push_str(polled["output"].as_str().unwrap_or_default());
        }
        assert!(seen.contains("ready"), "{seen}");
        let listed = run_write(&registry, json!({"action": "list"})).await;
        let sessions = listed["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{listed}");
        assert_eq!(sessions[0]["session_id"].as_u64(), Some(id));
        assert_eq!(sessions[0]["command"], "trap '' INT; echo ready; sleep 30");
        assert_eq!(sessions[0]["running"], true);
        assert_eq!(sessions[0]["tty"], true);
        assert!(sessions[0]["running_seconds"].as_f64().unwrap() > 0.0);

        // A command that ignores SIGINT survives an interrupt and a kill ends it.
        let survived = run_write(
            &registry,
            json!({"session_id": id, "action": "interrupt", "yield_time_ms": 400}),
        )
        .await;
        assert_eq!(survived["session_id"].as_u64(), Some(id), "{survived}");
        let killed = run_write(&registry, json!({"session_id": id, "action": "kill"})).await;
        assert!(killed["session_id"].is_null(), "{killed}");
        assert_eq!(killed["terminated"], true, "{killed}");
        let empty = run_write(&registry, json!({"action": "list"})).await;
        assert!(empty["sessions"].as_array().unwrap().is_empty(), "{empty}");
        let gone = run_write(&registry, json!({"session_id": id, "action": "kill"})).await;
        assert_eq!(gone["error_code"], "unknown_session", "{gone}");
        registry.shutdown_processes().await;
    }

    #[tokio::test]
    async fn close_stdin_sends_eof_on_pipes_and_on_a_terminal() {
        for tty in [false, true] {
            let registry = default_process_registry();
            let started = run_exec(
                &registry,
                json!({"cmd": "cat", "tty": tty, "yield_time_ms": 400}),
            )
            .await;
            let id = started["session_id"].as_u64().expect("cat waits for input");
            let echoed = run_write(
                &registry,
                json!({"session_id": id, "chars": "abc\n", "yield_time_ms": 400}),
            )
            .await;
            assert!(
                echoed["output"].as_str().unwrap().contains("abc"),
                "tty={tty}: {echoed}"
            );
            let closed = run_write(
                &registry,
                json!({"session_id": id, "action": "close_stdin", "yield_time_ms": 10000}),
            )
            .await;
            assert!(closed["session_id"].is_null(), "tty={tty}: {closed}");
            assert_eq!(closed["exit_code"].as_u64(), Some(0), "tty={tty}: {closed}");
            registry.shutdown_processes().await;
        }
    }

    #[tokio::test]
    async fn handle_controls_refuse_bad_requests() {
        let registry = default_process_registry();
        let unknown = run_write(&registry, json!({"session_id": 1, "action": "dance"})).await;
        assert_eq!(unknown["error_code"], "invalid_argument", "{unknown}");
        let started = run_exec(&registry, json!({"cmd": "sleep 30", "yield_time_ms": 250})).await;
        let id = started["session_id"].as_u64().unwrap();
        let chars = run_write(
            &registry,
            json!({"session_id": id, "action": "interrupt", "chars": "x"}),
        )
        .await;
        assert_eq!(chars["error_code"], "invalid_argument", "{chars}");
        let missing = run_write(&registry, json!({"action": "kill"})).await;
        assert_eq!(missing["error_code"], "missing_argument", "{missing}");
        let unknown_id =
            run_write(&registry, json!({"session_id": 999, "action": "interrupt"})).await;
        assert_eq!(unknown_id["error_code"], "unknown_session", "{unknown_id}");
        registry.shutdown_processes().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_and_terminate_cancel_monitor_before_signalling_group() {
        use rsid_core::process_control::recorded_group_signals::sent_to;

        for use_shutdown in [true, false] {
            let registry = default_process_registry();
            let mut command = tokio::process::Command::new("sh");
            command
                .args(["-c", "exec sleep 60"])
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = command.spawn().expect("spawn");
            let pgid = child.id().expect("pid") as i32;
            let state = ProcessState::new(None, 64, 64);
            state.arm_group(pgid);
            let terminate = CancellationToken::new();
            let signals_at_cancel = Arc::new(AtomicUsize::new(usize::MAX));
            let monitor_signals = Arc::clone(&signals_at_cancel);
            let monitor_terminate = terminate.clone();
            let monitor_state = Arc::clone(&state);
            let monitor = tokio::spawn(async move {
                monitor_terminate.cancelled().await;
                monitor_signals.store(sent_to(pgid), Ordering::Release);
                monitor_state.kill_and_disarm_group();
                let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            });
            let handle = Arc::new(ProcessHandle {
                terminate,
                state: Arc::clone(&state),
                monitor: Mutex::new(Some(monitor)),
            });
            registry.processes.lock().await.insert(1, handle);

            if use_shutdown {
                registry.shutdown_processes().await;
            } else {
                assert!(registry.terminate(1).await);
            }

            assert_eq!(
                signals_at_cancel.load(Ordering::Acquire),
                0,
                "use_shutdown={use_shutdown}: local process group was signalled before the monitor was cancelled"
            );
            assert_eq!(sent_to(pgid), 1, "use_shutdown={use_shutdown}");
            assert!(state.group.lock().unwrap().is_none());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervise_process_prefers_cancel_when_client_already_exited() {
        for iteration in 0..20 {
            let registry = default_process_registry();
            let mut command = tokio::process::Command::new("sh");
            command
                .args(["-c", "exit 0"])
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let child = command.spawn().expect("spawn");
            let pid = child.id().expect("pid") as i32;
            let state = ProcessState::new(None, 64, 64);
            state.arm_group(pid);
            #[cfg(target_os = "linux")]
            {
                waitid_leader_unreaped(pid).expect("waitid");
            }
            #[cfg(not(target_os = "linux"))]
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let terminate = CancellationToken::new();
            terminate.cancel();

            supervise_process(
                child,
                Arc::clone(&state),
                terminate,
                CancellationToken::new(),
                registry.notices_tx.clone(),
                Arc::clone(&registry),
                1,
                Vec::new(),
            )
            .await;

            assert!(
                state.terminated.load(Ordering::Acquire),
                "iteration {iteration}: monitor treated a cancelled process as a normal exit"
            );
        }
    }
}

#[cfg(test)]
#[path = "exec_registry_tests.rs"]
mod registry_tests;

#[cfg(test)]
#[path = "exec_credential_search_tests.rs"]
mod credential_search_tests;
