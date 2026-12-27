//! #9522 outcome 6: the daemon's provider process handle (`ProviderProcess`),
//! moved out of the old daemon (`rsid::session::types`) with a seam for the
//! scripted test process (`ScriptedProcess`, enabled only under `cfg(test)` or
//! feature `test-seam` so plain production builds never carry it).
//!
//! Covers graceful interrupt (`SIGINT` / cancellation token), forced kill
//! (worker scope + process group via `WorkerStopHandle` / task abort),
//! non-blocking liveness, exit evidence (`ProviderExit`: exit code or
//! terminating signal), and RAII drop-termination ([`ProcessTerminateGuard`])
//! so an aborted or errored launch/continue task cannot strand a live provider.

#[cfg(any(test, feature = "test-seam"))]
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
};

#[cfg(any(test, feature = "test-seam"))]
use rsid_core::error::DaemonError;
use rsid_core::error::Result;
use rsid_core::process_control::WorkerTerminateGuard;
use rsid_core::terminal_cause::ProviderExit;
use tokio_util::sync::CancellationToken;

use crate::agy::AgyProcess;
use crate::claude::{ClaudeProcess, turn_spool::DetachedTurn};
use crate::codex::CodexProcess;
use crate::codex_app_server::CodexAppServerProcess;
use crate::openai::OpenAiProcess;
use crate::provider_spawn::{HarnessProcess, SpawnedProcess};

/// Deterministic process seam for session lifecycle tests (moved from
/// `rsid::session::types::ScriptedProcess`, #9522 outcome 6).
#[cfg(any(test, feature = "test-seam"))]
#[derive(Clone, Debug)]
pub struct ScriptedProcess {
    pub alive: Arc<AtomicBool>,
    pub exit_code: Arc<AtomicI32>,
    pub interrupt_count: Arc<AtomicUsize>,
    pub kill_count: Arc<AtomicUsize>,
    pub exit_on_interrupt: bool,
    pub interrupt_fails: bool,
    pub kill_fails: bool,
}

#[cfg(any(test, feature = "test-seam"))]
impl ScriptedProcess {
    /// A running scripted process whose interrupt leaves it alive unless
    /// `exit_on_interrupt` is set and whose kill marks it exited with `-1`.
    #[must_use]
    pub fn running() -> Self {
        Self {
            alive: Arc::new(AtomicBool::new(true)),
            exit_code: Arc::new(AtomicI32::new(0)),
            interrupt_count: Arc::new(AtomicUsize::new(0)),
            kill_count: Arc::new(AtomicUsize::new(0)),
            exit_on_interrupt: false,
            interrupt_fails: false,
            kill_fails: false,
        }
    }

    pub fn interrupt(&self) -> Result<()> {
        self.interrupt_count.fetch_add(1, Ordering::SeqCst);
        if self.interrupt_fails {
            return Err(DaemonError::Process(
                "scripted interrupt failure".to_string(),
            ));
        }
        if self.exit_on_interrupt {
            self.exit_code.store(0, Ordering::SeqCst);
            self.alive.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    pub fn kill(&self) -> Result<()> {
        self.kill_count.fetch_add(1, Ordering::SeqCst);
        if self.kill_fails {
            return Err(DaemonError::Process("scripted kill failure".to_string()));
        }
        self.exit_code.store(-1, Ordering::SeqCst);
        self.alive.store(false, Ordering::SeqCst);
        Ok(())
    }

    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn try_exit_status(&self) -> Option<i32> {
        (!self.is_alive()).then(|| self.exit_code.load(Ordering::SeqCst))
    }
}

/// RAII guard that stops an owned provider if dropped before [`Self::disarm`]
/// is called (for example, when a launch/continue future exits early via `?`
/// or is aborted by shutdown drain during `after_spawn` or post-spawn setup).
///
/// Must be declared *after* the [`ProviderProcess`] or [`SpawnedProcess`] it
/// guards (or held alongside it in a struct field before it) so that this
/// guard drops *before* `CliTurnProcess::drop` releases its `WorkerStopHandle`.
pub struct ProcessTerminateGuard {
    kind: Option<TerminateGuardKind>,
}

enum TerminateGuardKind {
    Cli(WorkerTerminateGuard),
    InProcess {
        abort: tokio::task::AbortHandle,
        cancel: CancellationToken,
    },
    #[cfg(any(test, feature = "test-seam"))]
    Scripted(ScriptedProcess),
}

impl ProcessTerminateGuard {
    pub(crate) const fn cli(guard: WorkerTerminateGuard) -> Self {
        Self {
            kind: Some(TerminateGuardKind::Cli(guard)),
        }
    }

    pub(crate) const fn in_process(
        abort: tokio::task::AbortHandle,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            kind: Some(TerminateGuardKind::InProcess { abort, cancel }),
        }
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub(crate) const fn scripted(process: ScriptedProcess) -> Self {
        Self {
            kind: Some(TerminateGuardKind::Scripted(process)),
        }
    }

    /// Disarm the guard once the process has settled or ownership moved to a
    /// settled state. Dropping a disarmed guard sends no signal.
    pub fn disarm(&mut self) {
        if let Some(TerminateGuardKind::Cli(mut guard)) = self.kind.take() {
            guard.disarm();
        }
    }
}

impl Drop for ProcessTerminateGuard {
    fn drop(&mut self) {
        match self.kind.take() {
            Some(TerminateGuardKind::Cli(guard)) => drop(guard),
            Some(TerminateGuardKind::InProcess { abort, cancel }) => {
                cancel.cancel();
                abort.abort();
            }
            #[cfg(any(test, feature = "test-seam"))]
            Some(TerminateGuardKind::Scripted(process)) => {
                let _ = process.kill();
            }
            None => {}
        }
    }
}

/// A live provider process or task owned by the daemon's turn table.
pub enum ProviderProcess {
    Claude(ClaudeProcess),
    Codex(CodexProcess),
    Local(OpenAiProcess),
    Antigravity(AgyProcess),
    /// Codex running in app-server bidirectional JSON-RPC mode.
    CodexAppServer(CodexAppServerProcess),
    /// Direct API harness — task-based, no subprocess.
    Harness(HarnessProcess),
    /// Deterministic test-only process seam (#9522 outcome 6).
    #[cfg(any(test, feature = "test-seam"))]
    Scripted(ScriptedProcess),
}

impl From<SpawnedProcess> for ProviderProcess {
    fn from(spawned: SpawnedProcess) -> Self {
        match spawned {
            SpawnedProcess::Claude(process) => Self::Claude(process),
            SpawnedProcess::Codex(process) => Self::Codex(process),
            SpawnedProcess::Local(process) => Self::Local(process),
            SpawnedProcess::Antigravity(process) => Self::Antigravity(process),
            SpawnedProcess::Harness(process) => Self::Harness(process),
        }
    }
}

impl ProviderProcess {
    /// Detached turn handle, if this CLI process runs behind a turn shim.
    #[must_use]
    pub fn detached_turn(&self) -> Option<DetachedTurn> {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                process.detached.clone()
            }
            _ => None,
        }
    }

    pub fn prompt_transport_proven(&self) -> bool {
        match self {
            Self::Claude(p) | Self::Codex(p) | Self::Antigravity(p) => p.prompt_transport_proven(),
            // #9667: the loop holds its prompt before it reports `init`.
            Self::Harness(_) => true,
            _ => false,
        }
    }

    /// Request graceful interruption of the process or task (`SIGINT` for CLI
    /// children, cancellation token for in-process tasks).
    ///
    /// # Errors
    /// The underlying provider interrupt error.
    pub fn interrupt(&self) -> Result<()> {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                process.interrupt()
            }
            Self::Local(process) => process.interrupt(),
            Self::CodexAppServer(process) => process.interrupt(),
            Self::Harness(process) => process.interrupt(),
            #[cfg(any(test, feature = "test-seam"))]
            Self::Scripted(process) => process.interrupt(),
        }
    }

    /// Force-kill the process cohort (worker scope + process group) or abort
    /// the in-process task, and wait for a direct child to be reaped.
    ///
    /// # Errors
    /// The underlying provider kill error.
    pub async fn kill(&mut self) -> Result<()> {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                process.kill().await
            }
            Self::Local(process) => process.kill().await,
            Self::CodexAppServer(process) => process.kill().await,
            Self::Harness(process) => process.kill().await,
            #[cfg(any(test, feature = "test-seam"))]
            Self::Scripted(process) => process.kill(),
        }
    }

    /// Non-blocking liveness check. Returns `true` while the process or task is
    /// still running (or if its state cannot be read: fail closed so a caller
    /// never settles a row while the provider may still be alive).
    pub fn is_alive(&mut self) -> bool {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                !matches!(process.try_wait(), Ok(Some(_)))
            }
            Self::CodexAppServer(process) => !matches!(process.try_wait(), Ok(Some(_))),
            Self::Local(process) => !process.is_finished(),
            Self::Harness(process) => !process.is_finished(),
            #[cfg(any(test, feature = "test-seam"))]
            Self::Scripted(process) => process.is_alive(),
        }
    }

    /// Whether the provider runs inside the daemon process (no OS child and no
    /// process exit status).
    #[must_use]
    pub const fn is_in_process(&self) -> bool {
        matches!(self, Self::Local(_) | Self::Harness(_))
    }

    /// Alias matching `rsid::session::types::ProviderProcess::is_task_provider`.
    #[must_use]
    pub const fn is_task_provider(&self) -> bool {
        self.is_in_process()
    }

    /// OS pid of the provider subprocess; `None` for task providers or once reaped.
    #[must_use]
    pub fn os_pid(&self) -> Option<u32> {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                process.pid()
            }
            Self::CodexAppServer(process) => process.pid(),
            Self::Local(_) | Self::Harness(_) => None,
            #[cfg(any(test, feature = "test-seam"))]
            Self::Scripted(_) => None,
        }
    }

    /// Arm an RAII guard that stops this provider if dropped before being
    /// disarmed.
    #[must_use]
    pub fn terminate_on_drop(&self) -> ProcessTerminateGuard {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                ProcessTerminateGuard::cli(process.terminate_on_drop())
            }
            Self::CodexAppServer(process) => {
                ProcessTerminateGuard::cli(process.terminate_on_drop())
            }
            Self::Local(process) => {
                let (abort, cancel) = process.abort_handle();
                ProcessTerminateGuard::in_process(abort, cancel)
            }
            Self::Harness(process) => ProcessTerminateGuard::in_process(
                process.task_handle.abort_handle(),
                process.cancel.clone(),
            ),
            #[cfg(any(test, feature = "test-seam"))]
            Self::Scripted(process) => ProcessTerminateGuard::scripted(process.clone()),
        }
    }

    /// Non-blocking check for process exit code (`-1` when ended by a signal).
    pub fn try_exit_status(&mut self) -> Option<i32> {
        self.try_exit_evidence().map(exit_evidence_to_code)
    }

    /// Non-blocking exit evidence, preserving the terminating signal instead of
    /// collapsing it to `-1`.
    pub fn try_exit_evidence(&mut self) -> Option<ProviderExit> {
        let status = match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                process.try_wait().ok()?
            }
            Self::CodexAppServer(process) => process.try_wait().ok()?,
            Self::Local(_) | Self::Harness(_) => return None,
            #[cfg(any(test, feature = "test-seam"))]
            Self::Scripted(process) => return scripted_exit_evidence(process),
        };
        status.map(exit_status_to_evidence)
    }

    /// Wait for a subprocess provider to exit and return its exit evidence.
    /// Task-based providers return `Ok(None)` once their task finishes.
    ///
    /// # Errors
    /// The underlying child wait error.
    pub async fn wait_exit_evidence(&mut self) -> Result<Option<ProviderExit>> {
        match self {
            Self::Claude(process) | Self::Codex(process) | Self::Antigravity(process) => {
                let status = process.wait().await?;
                Ok(Some(exit_status_to_evidence(status)))
            }
            Self::CodexAppServer(process) => {
                let status = process.wait().await?;
                Ok(Some(exit_status_to_evidence(status)))
            }
            Self::Local(process) => {
                while !process.is_finished() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Ok(None)
            }
            Self::Harness(process) => {
                while !process.is_finished() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Ok(None)
            }
            #[cfg(any(test, feature = "test-seam"))]
            Self::Scripted(process) => {
                while process.is_alive() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Ok(scripted_exit_evidence(process))
            }
        }
    }
}

/// Convert [`ProviderExit`] to the numeric exit code `terminal_decision` reads
/// (`-1` when ended by a signal).
#[must_use]
pub const fn exit_evidence_to_code(exit: ProviderExit) -> i32 {
    match exit {
        ProviderExit::Code(code) => code,
        ProviderExit::Signal(_) => -1,
    }
}

fn exit_status_to_evidence(status: std::process::ExitStatus) -> ProviderExit {
    match status.code() {
        Some(code) => ProviderExit::Code(code),
        None => ProviderExit::Signal(exit_signal(&status).unwrap_or(0)),
    }
}

#[cfg(any(test, feature = "test-seam"))]
fn scripted_exit_evidence(process: &ScriptedProcess) -> Option<ProviderExit> {
    // A scripted code below -1 stands for the signal `-code`.
    process.try_exit_status().map(|code| match code {
        code if code < -1 => ProviderExit::Signal(-code),
        code => ProviderExit::Code(code),
    })
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scripted_process_interrupt_kill_liveness_and_signal_evidence() {
        let mut scripted = ScriptedProcess::running();
        scripted.exit_on_interrupt = true;
        let mut proc = ProviderProcess::Scripted(scripted.clone());
        assert!(proc.is_alive());
        assert_eq!(proc.try_exit_evidence(), None);
        assert_eq!(proc.os_pid(), None);
        assert!(!proc.is_in_process());

        proc.interrupt().expect("interrupt succeeds");
        assert_eq!(scripted.interrupt_count.load(Ordering::SeqCst), 1);
        assert!(!proc.is_alive());
        assert_eq!(proc.try_exit_evidence(), Some(ProviderExit::Code(0)));
        assert_eq!(proc.try_exit_status(), Some(0));

        // Interrupt fails -> escalate to kill; signal code below -1 maps to Signal.
        let mut stubborn = ScriptedProcess::running();
        stubborn.interrupt_fails = true;
        let mut proc = ProviderProcess::Scripted(stubborn.clone());
        assert!(proc.interrupt().is_err());
        assert!(proc.is_alive());
        proc.kill().await.expect("kill succeeds");
        assert_eq!(stubborn.kill_count.load(Ordering::SeqCst), 1);
        assert!(!proc.is_alive());
        assert_eq!(proc.try_exit_evidence(), Some(ProviderExit::Code(-1)));

        stubborn.exit_code.store(-9, Ordering::SeqCst);
        assert_eq!(proc.try_exit_evidence(), Some(ProviderExit::Signal(9)));
        assert_eq!(proc.try_exit_status(), Some(-1));

        // Kill failure keeps process alive so settlement does not fabricate exit.
        let mut unkillable = ScriptedProcess::running();
        unkillable.kill_fails = true;
        let mut proc = ProviderProcess::Scripted(unkillable);
        assert!(proc.kill().await.is_err());
        assert!(proc.is_alive());
    }

    #[test]
    fn terminate_on_drop_kills_unless_disarmed() {
        let scripted = ScriptedProcess::running();
        let mut proc = ProviderProcess::Scripted(scripted.clone());
        {
            let mut guard = proc.terminate_on_drop();
            guard.disarm();
        }
        assert!(proc.is_alive(), "disarmed guard must not kill");
        assert_eq!(scripted.kill_count.load(Ordering::SeqCst), 0);

        {
            let _guard = proc.terminate_on_drop();
        }
        assert!(!proc.is_alive(), "armed guard must kill on drop");
        assert_eq!(scripted.kill_count.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn destructuring_process_before_guard_kills_child_before_handle_release() {
        struct Holder {
            kill_guard: ProcessTerminateGuard,
            process: ProviderProcess,
        }

        // Spawn a real subprocess in its own process group with NO systemd
        // scope (`scope = None`): if `process` dropped before `kill_guard`,
        // `CliTurnProcess::drop` would release the `WorkerStopHandle` (clearing
        // the process group) and `kill_guard` would send nothing (#9522 W1).
        let mut cmd = tokio::process::Command::new("/bin/sleep");
        cmd.arg("30");
        unsafe {
            cmd.pre_exec(|| {
                if nix::libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn sleep");
        let pid = child.id().expect("sleep pid") as i32;
        let stop = rsid_core::process_control::WorkerStopHandle::new(Some(pid as u32), None);
        let process = ProviderProcess::Claude(crate::claude::ClaudeProcess::direct(child, stop));
        let kill_guard = process.terminate_on_drop();
        let holder = Holder {
            kill_guard,
            process,
        };

        {
            // Bind `process` BEFORE `kill_guard` (the fixed `run_turn` pattern).
            let Holder {
                process: _process,
                kill_guard: _kill_guard,
            } = holder;
            // Drop on early exit: `_kill_guard` drops first and SIGKILLs the PGID.
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let dead = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => stat
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    .is_some_and(|state| matches!(state, "Z" | "X" | "x")),
                Err(_) => true,
            };
            if dead {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(-pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
                panic!("child pid {pid} stayed alive: kill_guard dropped after process!");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}
