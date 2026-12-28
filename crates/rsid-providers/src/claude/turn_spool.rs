//! CLI turn spools shared by fresh launches and startup adoption.
use super::*;
use crate::store::provider_turn_custody::{
    NewProviderTurnCustody, ProviderTurnCursor, SpoolLock, open_spool_file, probe_spool_lock,
};
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use uuid::Uuid;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) enum TurnOutput {
    Claude,
    Codex {
        boundary: crate::codex::CodexTranscriptBoundary,
        #[serde(default)]
        rollouts: crate::codex::CodexRolloutScope,
    },
    /// #7473: agy 1.5.x `--output-format stream-json` lines. A struct variant,
    /// so an older spool record with fields still decodes.
    Antigravity {},
}

/// Only non-secret decoding state is durable. Credentials and transport
/// authority remain in the inherited environment, never in spool metadata.
pub(crate) fn available_shim(
    config: &LaunchConfig,
    runtime: Option<&crate::config::RuntimeConfig>,
    override_path: Option<&Path>,
) -> Option<PathBuf> {
    if config.rsi_session_id.is_none()
        || !runtime.is_some_and(|runtime| {
            runtime
                .turn_detach_enabled
                .load(std::sync::atomic::Ordering::Relaxed)
        })
    {
        return None;
    }
    let available = (|| -> Result<PathBuf> {
        let shim = match override_path {
            Some(path) => path.to_path_buf(),
            None => std::env::current_exe()?
                .parent()
                .ok_or_else(|| DaemonError::Process("daemon binary has no parent".into()))?
                .join(rsi_common::identity::HELPER_TURN_SHIM),
        };
        if !std::fs::metadata(&shim)?.is_file() {
            return Err(DaemonError::Process(
                "turn shim is not a regular file".into(),
            ));
        }
        #[cfg(unix)]
        nix::unistd::access(&shim, nix::unistd::AccessFlags::X_OK)
            .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        Ok(shim)
    })();
    match available {
        Ok(shim) => Some(shim),
        Err(error) => {
            // Keep the existing Claude diagnostic stable for operator logs.
            tracing::warn!(%error, "the turn shim is missing or not executable; falling back to direct Claude pipes");
            None
        }
    }
}

/// Prepare the detached transport without consuming execution authority.
/// Each provider binds and spawns this command at its registered boundary.
pub(crate) fn prepare_command(
    command: &Command,
    config: &LaunchConfig,
    invocation: Uuid,
    shim: &Path,
    output: TurnOutput,
    stdin: Option<&[u8]>,
    fence: &crate::worker_isolation::FencePlan,
) -> Result<(Command, DetachedTurn)> {
    #[cfg(not(unix))]
    return Err(DaemonError::Process(
        "detached CLI turns are unsupported on this platform".into(),
    ));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let state = config
            .rsi_socket
            .as_ref()
            .and_then(|path| path.parent())
            .ok_or_else(|| {
                DaemonError::Process("detached turn requires the daemon socket directory".into())
            })?;
        let turns = state.join("turns");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&turns)?;
        let spool = turns.join(invocation.to_string());
        std::fs::DirBuilder::new().mode(0o700).create(&spool)?;
        let write_private = |name: &str, bytes: &[u8]| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(spool.join(name))?;
            file.write_all(bytes)?;
            Ok(())
        };
        write_private("output.json", &serde_json::to_vec(&output)?)?;
        if let TurnOutput::Codex { rollouts, .. } = &output {
            write_launch_confinement(
                &spool,
                invocation,
                &LaunchConfinement {
                    fenced: fence.confines(),
                    rollouts: rollouts.clone(),
                    awaits_new_thread: config.resume_session_id.is_none(),
                    resumed_thread: config.resume_session_id.clone(),
                    pending_binding: None,
                    turn_started: false,
                },
            )?;
        }
        if let Some(stdin) = stdin {
            write_private("stdin", stdin)?;
        }
        let mut wrapped = wrap_command(command, shim, &spool);
        if stdin.is_some() {
            // wrap_command preserves literal argv; put shim options before --.
            let original = wrapped;
            wrapped = Command::new(shim);
            wrapped.arg("--stdin-file").arg(spool.join("stdin"));
            wrapped.args(original.as_std().get_args());
            if let Some(dir) = original.as_std().get_current_dir() {
                wrapped.current_dir(dir);
            }
            for (key, value) in original.as_std().get_envs() {
                match value {
                    Some(v) => {
                        wrapped.env(key, v);
                    }
                    None => {
                        wrapped.env_remove(key);
                    }
                }
            }
        }
        let mut wrapped =
            rsid_ops::process_scope::ScopedWorkerCommand::wrap_unspawned(&wrapped, invocation)?;
        // hub #6613: the shim and the provider it runs share the fence; the
        // spool it writes is granted.
        fence.apply(&mut wrapped, Some(&spool))?;
        let scope = rsid_ops::process_scope::command_scope(&wrapped);
        wrapped
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_tokio_process_group(&mut wrapped, ProcessContainment::Group)?;
        let mut turn = DetachedTurn::new(invocation, spool);
        turn.output = output;
        turn.scope = scope;
        turn.awaits_new_thread = config.resume_session_id.is_none();
        turn.resumed_thread = config.resume_session_id.clone();
        Ok((wrapped, turn))
    }
}

/// Test-only handle on the shim-identity wait of [`DetachedTurn::custody`]
/// (#2285): a test waits for the wait to park, then expires its 10 s deadline
/// explicitly instead of sleeping through it. The production deadline branch
/// (the typed `turn shim did not publish its identity` error) is the one taken.
#[cfg(any(test, feature = "test-seam"))]
#[derive(Clone, Default)]
pub(crate) struct IdentityDeadlineTrigger {
    expired: Arc<std::sync::atomic::AtomicBool>,
    parked: Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
pub struct DetachedTurn {
    output: TurnOutput,
    // Launch authority is daemon-owned; spool contents never select a kill target.
    scope: Option<String>,
    // macOS has no scope to kill: the descendant sweep armed on the shim command (#7310).
    sweep: Option<rsid_core::process_control::EscapeSweep>,
    auxiliary: Arc<Mutex<VecDeque<Vec<StreamEvent>>>>,
    pub invocation_id: Uuid,
    pub spool_dir: PathBuf,
    receipts: Arc<Mutex<VecDeque<Option<ProviderTurnCursor>>>>,
    start: Arc<Mutex<Option<std::result::Result<Uuid, String>>>>,
    ready: Arc<tokio::sync::Notify>,
    identity: Arc<Mutex<Option<(u32, Option<u64>)>>>,
    spawned: Option<u32>,
    pub complete: Arc<std::sync::atomic::AtomicBool>,
    // Terminal finalization can reread status after Finished removes the spool.
    exit: Arc<Mutex<Option<std::process::ExitStatus>>>,
    handed_off: Arc<std::sync::atomic::AtomicBool>,
    handoff: Arc<tokio::sync::Notify>,
    #[cfg(any(test, feature = "test-seam"))]
    identity_deadline: IdentityDeadlineTrigger,
    awaits_new_thread: bool,
    resumed_thread: Option<String>,
    pending_binding: Option<PendingCodexThreadBinding>,
    turn_started: bool,
    pub adopted: Option<crate::store::provider_turn_custody::ProviderTurnCustody>,
}

impl DetachedTurn {
    /// Attach the reader only after the provider's admitted spawn succeeds.
    pub(crate) fn into_process(
        self,
        child: tokio::process::Child,
    ) -> (CliTurnProcess, mpsc::Receiver<StreamEvent>) {
        let (tx, rx) = mpsc::channel(100);
        self.spawn_reader(tx);
        (CliTurnProcess::detached_child(child, self), rx)
    }

    /// Arm the macOS descendant reap for this turn's shim (a no-op elsewhere).
    pub(crate) fn set_escape_sweep(
        &mut self,
        sweep: Option<rsid_core::process_control::EscapeSweep>,
    ) {
        self.sweep = sweep;
    }

    pub(crate) fn set_spawned_pid(&mut self, pid: Option<u32>) {
        self.spawned = pid;
    }

    #[cfg(any(test, feature = "test-seam"))]
    #[must_use]
    pub fn with_spawned_pid_for_test(mut self, pid: u32) -> Self {
        self.spawned = Some(pid);
        self
    }

    pub(crate) fn escape_sweep(&self) -> Option<rsid_core::process_control::EscapeSweep> {
        self.sweep.clone()
    }

    pub fn awaits_new_thread(&self) -> bool {
        self.awaits_new_thread
    }

    pub fn codex_turn_started(&self) -> bool {
        self.turn_started
    }

    pub fn seed_resumed_thread(&mut self, thread: Option<&str>) {
        if !self.awaits_new_thread && self.resumed_thread.is_none() {
            self.resumed_thread = thread.map(str::to_owned);
        }
    }

    pub fn record_codex_thread_binding_pending(
        &self,
        thread: &str,
        pre_rotation_thread: Option<&str>,
    ) -> Result<()> {
        if !matches!(self.output, TurnOutput::Codex { .. }) {
            return Ok(());
        }
        update_launch_confinement(&self.spool_dir, self.invocation_id, |record| {
            if !record.awaits_new_thread && record.resumed_thread.is_some() {
                return false;
            }
            let pending = Some(PendingCodexThreadBinding {
                thread: thread.to_owned(),
                pre_rotation_thread: pre_rotation_thread.map(str::to_owned),
            });
            if record.pending_binding == pending {
                return false;
            }
            record.pending_binding = pending;
            true
        })
    }

    pub fn clear_codex_thread_binding_pending(&self) -> Result<()> {
        if !matches!(self.output, TurnOutput::Codex { .. }) {
            return Ok(());
        }
        update_launch_confinement(&self.spool_dir, self.invocation_id, |record| {
            record.pending_binding.take().is_some()
        })
    }

    pub fn record_codex_thread_bound(&self, thread: &str) -> Result<()> {
        if !matches!(self.output, TurnOutput::Codex { .. }) {
            return Ok(());
        }
        update_launch_confinement(&self.spool_dir, self.invocation_id, |record| {
            if !record.awaits_new_thread && record.resumed_thread.is_some() {
                return record.pending_binding.take().is_some();
            }
            record.awaits_new_thread = false;
            record.resumed_thread = Some(thread.to_owned());
            record.pending_binding = None;
            true
        })
    }

    pub fn reconcile_codex_thread_binding(&mut self, stored_thread: Option<&str>) -> Result<()> {
        if !matches!(self.output, TurnOutput::Codex { .. }) {
            return Ok(());
        }
        let Some(pending) = self.pending_binding.clone() else {
            return Ok(());
        };
        if self.resumed_thread.is_some() {
            self.clear_codex_thread_binding_pending()?;
            self.pending_binding = None;
            return Ok(());
        }
        if pending.committed_in_store(stored_thread) {
            self.record_codex_thread_bound(&pending.thread)?;
            self.awaits_new_thread = false;
            self.resumed_thread = Some(pending.thread);
            self.pending_binding = None;
        } else {
            self.clear_codex_thread_binding_pending()?;
            self.pending_binding = None;
        }
        Ok(())
    }

    pub fn has_confirmed_private_codex_binding(&self, stored_thread: Option<&str>) -> bool {
        self.uses_private_codex_history()
            && !self.awaits_new_thread
            && self
                .resumed_thread
                .as_deref()
                .is_some_and(|bound| stored_thread == Some(bound))
    }

    pub fn record_codex_turn_started(&self) -> Result<()> {
        if !matches!(self.output, TurnOutput::Codex { .. }) {
            return Ok(());
        }
        update_launch_confinement(&self.spool_dir, self.invocation_id, |record| {
            let changed = record.awaits_new_thread || !record.turn_started;
            record.awaits_new_thread = false;
            record.turn_started = true;
            changed
        })
    }

    pub fn uses_private_codex_history(&self) -> bool {
        matches!(
            &self.output,
            TurnOutput::Codex { rollouts, .. } if rollouts.uses_private_home()
        )
    }

    pub fn new(invocation_id: Uuid, spool_dir: PathBuf) -> Self {
        Self {
            output: TurnOutput::Claude,
            scope: None,
            sweep: None,
            auxiliary: Arc::default(),
            invocation_id,
            spool_dir,
            receipts: Arc::default(),
            start: Arc::default(),
            ready: Arc::default(),
            identity: Arc::default(),
            spawned: None,
            complete: Arc::default(),
            exit: Arc::default(),
            handed_off: Arc::default(),
            handoff: Arc::default(),
            #[cfg(any(test, feature = "test-seam"))]
            identity_deadline: IdentityDeadlineTrigger::default(),
            awaits_new_thread: false,
            resumed_thread: None,
            pending_binding: None,
            turn_started: false,
            adopted: None,
        }
    }

    pub(crate) fn adopt(row: crate::store::provider_turn_custody::ProviderTurnCustody) -> Self {
        let mut turn = Self::new(row.invocation_id, row.spool_dir.clone());
        *turn.identity.lock().unwrap() = Some((row.pid, row.start_time));
        turn.scope = row.worker_scope.clone();
        // macOS has no scope to kill: re-arm the descendant sweep from the surviving shim's own
        // environment, or say that this adopted turn has none (#7350 W1, #1369).
        #[cfg(target_os = "macos")]
        match rsid_core::process_control::EscapeSweep::readopt(row.pid, row.start_time) {
            Ok(sweep) => turn.sweep = Some(sweep),
            Err(reason) => tracing::warn!(
                target: "rsid::signal",
                invocation_id = %row.invocation_id,
                pid = row.pid,
                reason = reason.as_str(),
                "adopted turn has no descendant sweep: its orphans are not reaped when it ends or is stopped",
            ),
        }
        turn.adopted = Some(row);
        turn
    }

    pub fn adopt_with_output(
        row: crate::store::provider_turn_custody::ProviderTurnCustody,
        provider: rsi_common::SessionProvider,
        sandbox_root: Option<&Path>,
    ) -> Result<Self> {
        let confinement = match provider {
            rsi_common::SessionProvider::Codex => read_launch_confinement(&row)?,
            _ => None,
        };
        let manager_root = confinement
            .as_ref()
            .filter(|record| sandbox_root.is_none() && record.fenced)
            .and_then(|record| record.rollouts.fenced_home())
            .and_then(|home| crate::worker_isolation::recorded_manager_root(row.session_id, home));
        let mut turn = Self::adopt(row);
        let record = read_spool_record(&turn.spool_dir.join("output.json"), OUTPUT_RECORD_MAX);
        turn.output = match record {
            Ok(bytes) if bytes.len() as u64 > OUTPUT_RECORD_MAX => {
                return Err(DaemonError::Process(
                    "turn decoder record is oversized".into(),
                ));
            }
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && provider == rsi_common::SessionProvider::Claude =>
            {
                TurnOutput::Claude
            }
            Err(error) => return Err(error.into()),
        };
        if !matches!(
            (&turn.output, provider),
            (TurnOutput::Claude, rsi_common::SessionProvider::Claude)
                | (TurnOutput::Codex { .. }, rsi_common::SessionProvider::Codex)
                | (
                    TurnOutput::Antigravity { .. },
                    rsi_common::SessionProvider::Antigravity
                )
        ) {
            return Err(DaemonError::Process(
                "detached turn decoder does not match provider".into(),
            ));
        }
        if let TurnOutput::Codex { rollouts, .. } = &mut turn.output {
            *rollouts = match confinement.as_ref() {
                Some(record) if record.rollouts.has_retained_home() => record.rollouts.clone(),
                _ => adopted_rollout_scope(
                    confinement.as_ref(),
                    crate::worker_isolation::mode(),
                    sandbox_root.or(manager_root.as_deref()),
                )?,
            };
            if let Some(record) = confinement.as_ref() {
                turn.awaits_new_thread = record.awaits_new_thread;
                turn.resumed_thread = record.resumed_thread.clone();
                turn.pending_binding = record.pending_binding.clone();
                turn.turn_started = record.turn_started;
            }
        }
        Ok(turn)
    }

    pub fn next_auxiliary(&self) -> Vec<StreamEvent> {
        self.auxiliary
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default()
    }

    /// Kill every process left in the turn's recorded scope, including
    /// descendants that escaped the shim's process group (#2007).
    pub(crate) fn kill_recorded_scope(&self) {
        if let Some(unit) = &self.scope {
            rsid_core::process_control::kill_worker_scope(unit, nix::sys::signal::Signal::SIGKILL);
        }
        // An adopted turn has no stop handle holding its child: sweep here, fenced to the
        // shim's recorded incarnation (macOS; a launched turn is swept by its own handle).
        #[cfg(target_os = "macos")]
        if let (Some(sweep), Some(row)) = (&self.sweep, &self.adopted) {
            if let Some(pid) = i32::try_from(row.pid).ok().filter(|pid| *pid > 1) {
                sweep
                    .sweep_report(Some(nix::unistd::Pid::from_raw(pid)))
                    .log("an adopted turn was force-stopped");
            }
        }
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.identity.lock().unwrap().map(|(pid, _)| pid)
    }

    #[cfg(not(unix))]
    pub(crate) fn exit_status(&self) -> Result<Option<std::process::ExitStatus>> {
        Err(DaemonError::Process(
            "detached turn adoption is unsupported on this platform".into(),
        ))
    }

    #[cfg(unix)]
    pub(crate) fn exit_status(&self) -> Result<Option<std::process::ExitStatus>> {
        use std::os::unix::process::ExitStatusExt;
        if let Some(status) = *self.exit.lock().unwrap() {
            return Ok(Some(status));
        }
        if matches!(probe_spool_lock(&self.spool_dir)?, SpoolLock::Held(_)) {
            return Ok(None);
        }
        let failed = std::process::ExitStatus::from_raw(1 << 8);
        let bytes = match read_spool_record(&self.spool_dir.join("exit.json"), EXIT_RECORD_MAX) {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
                ) =>
            {
                return Ok(Some(failed));
            }
            other => other?,
        };
        // The reader reports corrupt exit records as terminal output errors.
        // Once the lock is released, a malformed record must still settle the
        // process rather than masquerading as a live shim.
        let record: Value = match serde_json::from_slice(&bytes) {
            Ok(record) if bytes.len() as u64 <= EXIT_RECORD_MAX => record,
            _ => return Ok(Some(failed)),
        };
        let raw = if let Some(code) = record.get("exit_code").and_then(Value::as_i64) {
            i32::try_from(code)
                .ok()
                .filter(|code| (0..=255).contains(code))
                .unwrap_or(1)
                << 8
        } else if let Some(signal) = record.get("signal").and_then(Value::as_i64) {
            i32::try_from(signal)
                .ok()
                .filter(|signal| (1..=127).contains(signal))
                .unwrap_or(1 << 8)
        } else {
            1 << 8
        };
        let status = std::process::ExitStatus::from_raw(raw);
        *self.exit.lock().unwrap() = Some(status);
        Ok(Some(status))
    }

    /// Read terminal evidence already committed before the handoff. Do not
    /// replay events or accounting; use the same bounded framing as the tail.
    pub async fn consumed_terminal_event(&self) -> Result<Option<StreamEvent>> {
        let Some(row) = &self.adopted else {
            return Ok(None);
        };
        if row.stdout_offset == 0 {
            return Ok(None);
        }
        let mut file = open_spool_stream(&self.spool_dir.join("stdout"))?.take(row.stdout_offset);
        let mut tail = self.line_tail();
        let mut agy = self.agy_decoder();
        let mut last = None;
        let mut thread_id = self.resumed_thread.clone();
        let mut turn_started = self.turn_started;
        let mut bytes = [0u8; 65536];
        loop {
            let count = file.read(&mut bytes).await?;
            if count == 0 {
                break;
            }
            for mut frame in tail.push(&bytes[..count]) {
                if matches!(self.output, TurnOutput::Codex { .. }) {
                    frame.event = decode_codex(frame.event, &mut thread_id, &mut turn_started);
                }
                let events = match &mut agy {
                    Some(decoder) => decoder.decode(frame.event),
                    None => vec![frame.event],
                };
                for event in events {
                    if event.event_type == "result"
                        || (event.event_type == "process_error"
                            && event.data.get("terminal").and_then(Value::as_bool) == Some(true))
                    {
                        last = Some(event);
                    }
                }
            }
        }
        if tail.offset != row.stdout_offset || tail.has_partial() {
            return Err(DaemonError::Process(
                "turn custody cursor is not a complete stdout boundary".into(),
            ));
        }
        Ok(last)
    }

    /// Resolves once an identity wait has polled and found no shim identity.
    #[cfg(any(test, feature = "test-seam"))]
    pub(crate) async fn identity_wait_parked_for_test(&self) {
        self.identity_deadline.parked.notified().await;
    }

    /// Expire the identity wait's deadline now (the test-only trigger).
    #[cfg(any(test, feature = "test-seam"))]
    pub(crate) fn expire_identity_deadline_for_test(&self) {
        self.identity_deadline
            .expired
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn identity_deadline_expired(&self, deadline: tokio::time::Instant) -> bool {
        #[cfg(any(test, feature = "test-seam"))]
        if self
            .identity_deadline
            .expired
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return true;
        }
        tokio::time::Instant::now() >= deadline
    }

    pub fn leave_running(&self) {
        self.handed_off
            .store(true, std::sync::atomic::Ordering::Release);
        self.handoff.notify_waiters();
    }

    pub fn is_handed_off(&self) -> bool {
        self.handed_off.load(std::sync::atomic::Ordering::Acquire)
    }

    pub async fn wait_for_handoff(&self) {
        loop {
            let notified = self.handoff.notified();
            // Register before checking, so notify_waiters cannot be lost.
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_handed_off() {
                return;
            }
            notified.await;
        }
    }

    pub fn start(&self, result: std::result::Result<Uuid, String>) {
        *self.start.lock().unwrap() = Some(result);
        self.ready.notify_one();
    }

    pub fn next_receipt(&self) -> Option<ProviderTurnCursor> {
        self.receipts.lock().unwrap().pop_front().flatten()
    }

    pub async fn custody(&self, session_id: Uuid, boot_id: Uuid) -> Result<NewProviderTurnCustody> {
        self.custody_with(session_id, boot_id, pid_start_time, |pid| {
            self.spawned == Some(pid) || pid_carries_invocation(pid, self.invocation_id)
        })
        .await
    }

    /// [`Self::custody`] with the start-time reader injected (a test stands in
    /// for a read that fails and then succeeds).
    async fn custody_with(
        &self,
        session_id: Uuid,
        boot_id: Uuid,
        read_start_time: impl Fn(u32) -> Option<u64>,
        proven: impl Fn(u32) -> bool,
    ) -> Result<NewProviderTurnCustody> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(pid) = self.shim_pid()? {
                let mut identity = self.identity.lock().unwrap();
                let start_time = match *identity {
                    // Recording site of a start time that the first read missed:
                    // `shim_pid()` just proved the identity pid still matches the
                    // record, so this read is of the same recorded pid. A recorded
                    // value is never read again or overwritten.
                    Some((known_pid, None)) if known_pid == pid => {
                        let start_time = read_start_time(pid);
                        if start_time.is_some() {
                            *identity = Some((pid, start_time));
                        }
                        start_time
                    }
                    Some((known_pid, start_time)) if known_pid == pid => start_time,
                    Some(_) => {
                        return Err(DaemonError::Process("turn shim identity changed".into()));
                    }
                    None => {
                        // #8894: shim.json is worker-writable; only a pid the daemon proved is recorded.
                        if !proven(pid) {
                            return Err(DaemonError::Process(
                                "turn_shim_identity_refused: shim.json names a process this turn did not launch"
                                    .into(),
                            ));
                        }
                        let start_time = read_start_time(pid);
                        *identity = Some((pid, start_time));
                        start_time
                    }
                };
                return Ok(NewProviderTurnCustody {
                    worker_scope: self.scope.clone(),
                    invocation_id: self.invocation_id,
                    session_id,
                    spool_dir: self.spool_dir.clone(),
                    pid,
                    start_time,
                    boot_id,
                });
            }
            if self.identity_deadline_expired(deadline) {
                return Err(DaemonError::Process(
                    "turn shim did not publish its identity".into(),
                ));
            }
            #[cfg(any(test, feature = "test-seam"))]
            self.identity_deadline.parked.notify_one();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    fn shim_pid(&self) -> Result<Option<u32>> {
        let path = self.spool_dir.join("shim.json");
        let bytes = match read_spool_record(&path, 1024) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        if bytes.len() > 1024 {
            return Err(DaemonError::Process(
                "turn shim identity is oversized".into(),
            ));
        }
        let data: Value = serde_json::from_slice(&bytes)?;
        let pid = data
            .get("pid")
            .and_then(Value::as_u64)
            .filter(|pid| *pid > 0 && *pid <= i32::MAX as u64)
            .ok_or_else(|| DaemonError::Process("invalid turn shim PID".into()))?;
        Ok(Some(pid as u32))
    }

    pub fn signal(&self, signal: nix::sys::signal::Signal) -> Result<()> {
        if self.is_handed_off() {
            return Ok(());
        }
        if self.identity.lock().unwrap().is_none() {
            return Err(DaemonError::Process(
                "turn_shim_identity_pending: cannot signal before the shim publishes its identity"
                    .into(),
            ));
        }
        if let Some(row) = &self.adopted {
            if !row.is_adoptable()? {
                if !lock_held(&self.spool_dir)? {
                    return Ok(());
                }
                return Err(DaemonError::Process(
                    "adopted turn identity cannot be proven".into(),
                ));
            }
        }
        // Fresh-launch custody only: a unique private spool cannot be reused.
        // The held lock and PID start time fence signaling after the shim exits.
        // #8880: a planted lock proves nothing, so the PID proof below decides.
        if matches!(
            probe_spool_lock(&self.spool_dir)?,
            SpoolLock::Missing | SpoolLock::Free(_)
        ) {
            return Ok(());
        }
        let identity = *self.identity.lock().unwrap();
        if let Some((pid, start_time)) = identity {
            if self.shim_pid()? != Some(pid) {
                return Err(DaemonError::Process("turn shim identity changed".into()));
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if !pid_incarnation_proven(pid, start_time, pid_start_time) {
                return Err(DaemonError::Process(
                    "turn shim PID identity cannot be proven".into(),
                ));
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let _ = start_time;
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal)
                .map_err(|e| DaemonError::Process(format!("turn shim signal failed: {e}")))?;
        }
        Ok(())
    }

    async fn send(
        &self,
        tx: &mpsc::Sender<StreamEvent>,
        event: StreamEvent,
        receipt: Option<ProviderTurnCursor>,
    ) -> bool {
        self.send_with_auxiliary(tx, event, receipt, Vec::new())
            .await
    }

    async fn send_with_auxiliary(
        &self,
        tx: &mpsc::Sender<StreamEvent>,
        event: StreamEvent,
        receipt: Option<ProviderTurnCursor>,
        auxiliary: Vec<StreamEvent>,
    ) -> bool {
        self.receipts.lock().unwrap().push_back(receipt);
        self.auxiliary.lock().unwrap().push_back(auxiliary);
        tx.send(event).await.is_ok()
    }

    pub fn spawn_reader(&self, tx: mpsc::Sender<StreamEvent>) {
        let turn = self.clone();
        tokio::spawn(async move {
            let boot = loop {
                let notified = turn.ready.notified();
                let result = turn.start.lock().unwrap().clone();
                if let Some(result) = result {
                    break result;
                }
                tokio::select! { _ = notified => {}, _ = tx.closed() => return }
            };
            let result = tokio::select! {
                biased;
                _ = turn.wait_for_handoff() => return,
                result = async { match boot {
                Ok(boot) => turn.read(&tx, boot).await,
                Err(error) => Err(DaemonError::Process(error)),
            } } => result,
            };
            if let Err(error) = result {
                if turn.is_handed_off() {
                    return;
                }
                let _ = turn.signal(nix::sys::signal::Signal::SIGTERM);
                turn.send(&tx, terminal_error(error.to_string()), None)
                    .await;
            }
        });
    }

    // #7763: an adopted Claude turn's monitor rebuilds what its predecessor counted from the stdout that predecessor consumed.
    pub async fn replay_consumed_stdout(&self, mut each: impl FnMut(&StreamEvent)) -> Result<()> {
        let offset = self.adopted.as_ref().map_or(0, |row| row.stdout_offset);
        if offset == 0 || !matches!(self.output, TurnOutput::Claude) {
            return Ok(());
        }
        let mut file = open_spool_stream(&self.spool_dir.join("stdout"))?.take(offset);
        let mut replay = self.line_tail();
        let mut bytes = vec![0u8; 65536];
        loop {
            let count = file.read(&mut bytes).await?;
            if count == 0 {
                break;
            }
            for frame in replay.push(&bytes[..count]) {
                each(&frame.event);
            }
        }
        if replay.offset != offset || replay.has_partial() {
            return Err(DaemonError::Process(
                "turn custody cursor is not a complete stdout boundary".into(),
            ));
        }
        Ok(())
    }

    async fn read(&self, tx: &mpsc::Sender<StreamEvent>, boot_id: Uuid) -> Result<()> {
        let offset = self.adopted.as_ref().map_or(0, |row| row.stdout_offset);
        let mut codex = if let TurnOutput::Codex { boundary, rollouts } = &self.output {
            Some(crate::codex::DetachedCodexDecoder::new(
                boundary.clone(),
                rollouts.clone(),
                self.resumed_thread.clone(),
                self.turn_started,
            ))
        } else {
            None
        };
        let mut agy = self.agy_decoder();
        // Rebuild decoding and correlation state without sending consumed stdout.
        if offset > 0 && (codex.is_some() || agy.is_some()) {
            let mut file = open_spool_stream(&self.spool_dir.join("stdout"))?.take(offset);
            let mut replay = self.line_tail();
            let mut bytes = [0u8; 65536];
            loop {
                let count = file.read(&mut bytes).await?;
                if count == 0 {
                    break;
                }
                for frame in replay.push(&bytes[..count]) {
                    if let Some(decoder) = &mut codex {
                        decoder.rehydrate(frame.event).await;
                    } else if let Some(decoder) = &mut agy {
                        decoder.decode(frame.event);
                    }
                }
            }
            if replay.offset != offset || replay.has_partial() {
                return Err(DaemonError::Process(
                    "turn custody cursor is not a complete stdout boundary".into(),
                ));
            }
        }
        let mut tail = LineTail {
            offset,
            start: offset,
            ..self.line_tail()
        };
        let mut position = offset;
        let mut stderr_tail = StderrTail::default();
        if codex.is_some() && self.adopted.is_some() {
            // Skip stderr lines a previous daemon already delivered.
            stderr_tail.position = self.load_stderr_cursor();
            stderr_tail.stored = stderr_tail.position;
        }
        loop {
            let done = spool_record_present(&self.spool_dir.join("exit.json"))
                && !lock_held(&self.spool_dir)?;
            if done {
                self.remove_stdin()?;
            }
            if let Some(decoder) = &mut codex {
                if !self
                    .read_codex_stderr(tx, decoder, &mut stderr_tail, done)
                    .await?
                {
                    return Ok(());
                }
            }
            match open_spool_stream(&self.spool_dir.join("stdout")) {
                Ok(mut file) => {
                    if file.metadata().await?.len() < position {
                        return Err(DaemonError::Process("turn stdout spool shrank".into()));
                    }
                    file.seek(std::io::SeekFrom::Start(position)).await?;
                    let mut bytes = [0u8; 65536];
                    loop {
                        let count = file.read(&mut bytes).await?;
                        if count == 0 {
                            break;
                        }
                        position += count as u64;
                        for mut frame in tail.push(&bytes[..count]) {
                            let auxiliary = if let Some(decoder) = &mut codex {
                                let (event, auxiliary, context) = decoder.decode(frame.event).await;
                                frame.event = event;
                                if let Some(context) = context {
                                    self.send(tx, context, None).await;
                                }
                                auxiliary
                            } else {
                                Vec::new()
                            };
                            let receipt = ProviderTurnCursor {
                                invocation_id: self.invocation_id,
                                boot_id,
                                expected_offset: frame.start,
                                next_offset: frame.end,
                            };
                            let terminal = frame.event.event_type == "process_error"
                                && frame.event.data.get("terminal").and_then(Value::as_bool)
                                    == Some(true);
                            // #7473: one agy line may yield several events; the
                            // last carries the line's cursor receipt.
                            if let Some(decoder) = &mut agy {
                                let mut events = decoder.decode(frame.event);
                                frame.event = events.pop().unwrap_or_else(checkpoint);
                                for event in events {
                                    if !self.send(tx, event, None).await {
                                        return Ok(());
                                    }
                                }
                            }
                            if !self
                                .send_with_auxiliary(tx, frame.event, Some(receipt), auxiliary)
                                .await
                            {
                                return Ok(());
                            }
                            if terminal {
                                self.terminate_shim().await?;
                                return Ok(());
                            }
                        }
                        // #8880: a sparse spool costs the worker nothing, so an endless line is refused.
                        if tail.offset - tail.start > UNTERMINATED_LINE_MAX {
                            return Err(DaemonError::Process(
                                "turn stdout line never ends within its bound".into(),
                            ));
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && !done => {}
                Err(error) => return Err(error.into()),
            }
            if done {
                if tail.has_partial() {
                    return Err(DaemonError::Process(
                        "turn ended with an incomplete stdout line".into(),
                    ));
                }
                let record = read_spool_record(&self.spool_dir.join("exit.json"), EXIT_RECORD_MAX)?;
                if record.len() as u64 > EXIT_RECORD_MAX {
                    return Err(DaemonError::Process("turn exit record is oversized".into()));
                }
                let record: Value = serde_json::from_slice(&record)?;
                let completion_error = record.get("error").and_then(Value::as_str);
                if completion_error.is_none()
                    && record.get("exit_code").and_then(Value::as_i64).is_none()
                    && record.get("signal").and_then(Value::as_i64).is_none()
                {
                    return Err(DaemonError::Process(
                        "turn shim exit record has no outcome".into(),
                    ));
                }
                if let Some(decoder) = &mut codex {
                    for event in decoder.finish_stderr() {
                        self.send(tx, event, None).await;
                    }
                } else if let Some(file) = optional_spool_stream(&self.spool_dir.join("stderr"))? {
                    let mut bytes = Vec::new();
                    file.take(PROVIDER_MAX_STDERR_BYTES as u64 + 1)
                        .read_to_end(&mut bytes)
                        .await?;
                    if bytes.len() > PROVIDER_MAX_STDERR_BYTES {
                        return Err(DaemonError::Process(
                            "provider stderr exceeded its bound".into(),
                        ));
                    }
                    let text = String::from_utf8(bytes)
                        .map_err(|e| DaemonError::Process(e.to_string()))?;
                    // #7558: a Claude turn's expected trust notice is not a
                    // diagnostic, exactly as on the direct pipe.
                    let claude = matches!(self.output, TurnOutput::Claude);
                    let text = text
                        .lines()
                        .filter(|s| !s.trim().is_empty())
                        .filter(|s| {
                            !(claude
                                && super::stderr_notice::is_untrusted_workspace_allow_notice(s))
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.is_empty() {
                        self.send(
                            tx,
                            StreamEvent {
                                event_type: "process_error".into(),
                                data: serde_json::json!({"error": rsi_common::process_error::redact(&text), "source": "stderr"}),
                            },
                            None,
                        )
                        .await;
                    }
                }
                if let Some(event) = agy.as_mut().and_then(|decoder| decoder.finish()) {
                    if !self.send(tx, event, None).await {
                        return Ok(());
                    }
                }
                if let Some(error) = completion_error {
                    if !self.send(tx, terminal_error(error.to_string()), None).await {
                        return Ok(());
                    }
                }
                // Keep terminal evidence in the shared handle before custody
                // settlement removes the files used by adopted-process waits.
                let _ = self.exit_status()?;
                self.complete
                    .store(true, std::sync::atomic::Ordering::Release);
                return Ok(());
            }
            if let Some(decoder) = &mut codex {
                if let Some(event) = decoder.poll_context().await {
                    self.send(tx, event, None).await;
                }
            }
            // Missing lock before identity creation is a launch in progress.
            // After identity exists, unlocked-without-exit means abandonment.
            // #8894: a recorded identity outlives an unlinked or replaced shim.json.
            let published = self.identity.lock().unwrap().is_some()
                || spool_record_present(&self.spool_dir.join("shim.json"));
            if published && !lock_held(&self.spool_dir)? {
                if spool_record_present(&self.spool_dir.join("exit.json")) {
                    continue;
                }
                return Err(DaemonError::Process(
                    "turn shim released its lock without an exit record".into(),
                ));
            }
            if tx.is_closed() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    /// SIGTERM the shim for a terminal diagnostic. The shim identity may not be
    /// published or provable yet, so retry briefly; a shim that still cannot
    /// be signalled fails the turn rather than leaving the provider running
    /// unmonitored.
    async fn terminate_shim(&self) -> Result<()> {
        let mut attempts = 0;
        loop {
            match self.signal(nix::sys::signal::Signal::SIGTERM) {
                Ok(()) => return Ok(()),
                Err(error) if attempts >= SHIM_SIGNAL_RETRIES => {
                    return Err(DaemonError::Process(format!(
                        "provider shim could not be terminated after a terminal diagnostic: {error}"
                    )));
                }
                Err(_) => {
                    attempts += 1;
                    tokio::time::sleep(SHIM_SIGNAL_RETRY_DELAY).await;
                }
            }
        }
    }

    fn stderr_cursor_path(&self) -> PathBuf {
        self.spool_dir.join("stderr.cursor")
    }

    /// Daemon-private byte offset of the first undelivered stderr line. A
    /// missing or malformed cursor means nothing was delivered.
    fn load_stderr_cursor(&self) -> u64 {
        let Ok(bytes) = read_spool_record(&self.stderr_cursor_path(), 32) else {
            return 0;
        };
        std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    fn store_stderr_cursor(&self, tail: &mut StderrTail) {
        let offset = tail.position - tail.pending.len() as u64;
        if offset == tail.stored {
            return;
        }
        tail.stored = offset;
        let path = self.stderr_cursor_path();
        let temp = self.spool_dir.join("stderr.cursor.tmp");
        if let Err(error) = replace_spool_file(&temp, &path, offset.to_string().as_bytes()) {
            tracing::warn!(invocation_id = %self.invocation_id, %error, "turn stderr cursor write failed");
        }
    }

    fn remove_stdin(&self) -> Result<()> {
        match std::fs::remove_file(self.spool_dir.join("stdin")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    async fn read_codex_stderr(
        &self,
        tx: &mpsc::Sender<StreamEvent>,
        decoder: &mut crate::codex::DetachedCodexDecoder,
        tail: &mut StderrTail,
        done: bool,
    ) -> Result<bool> {
        let mut file = match open_spool_stream(&self.spool_dir.join("stderr")) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !done => return Ok(true),
            Err(error) => return Err(error.into()),
        };
        if file.metadata().await?.len() < tail.position {
            return Err(DaemonError::Process("turn stderr spool shrank".into()));
        }
        file.seek(std::io::SeekFrom::Start(tail.position)).await?;
        let mut bytes = [0u8; 65536];
        loop {
            let count = file.read(&mut bytes).await?;
            if count == 0 {
                break;
            }
            tail.position += count as u64;
            for byte in &bytes[..count] {
                let event = if *byte == b'\n' {
                    tail.line(decoder)
                } else if tail.pending.len() >= PROVIDER_MAX_LINE_BYTES {
                    Some(crate::codex::detached_stderr_error(
                        format!(
                            "provider stderr line exceeded {}-byte bound",
                            PROVIDER_MAX_LINE_BYTES
                        ),
                        "provider_output_overflow",
                    ))
                } else {
                    tail.pending.push(*byte);
                    None
                };
                if let Some(event) = event {
                    let overflow = event.data["error_class"] == "provider_output_overflow"
                        || event.data["error_class"] == "provider_output_read_error";
                    if overflow {
                        // The dead line is consumed; an adopter must not replay it.
                        tail.pending.clear();
                        self.store_stderr_cursor(tail);
                    }
                    let sent = self.send(tx, event, None).await;
                    if overflow {
                        // Report first, then stop the provider; a shim that cannot
                        // be signalled fails the turn instead of running unmonitored.
                        self.terminate_shim().await?;
                        return Ok(false);
                    }
                    if !sent {
                        return Ok(false);
                    }
                }
            }
        }
        if done && !tail.pending.is_empty() {
            if let Some(event) = tail.line(decoder) {
                self.send(tx, event, None).await;
            }
        }
        self.store_stderr_cursor(tail);
        Ok(true)
    }

    /// Stdout framing for this turn's provider (#7473: agy lines carry `event`).
    fn line_tail(&self) -> LineTail {
        LineTail {
            agy: matches!(self.output, TurnOutput::Antigravity { .. }),
            ..LineTail::default()
        }
    }

    fn agy_decoder(&self) -> Option<crate::agy::stream::AgyStreamDecoder> {
        matches!(self.output, TurnOutput::Antigravity { .. }).then(Default::default)
    }
}

fn checkpoint() -> StreamEvent {
    StreamEvent {
        event_type: "turn_spool_checkpoint".into(),
        data: serde_json::json!({}),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PendingCodexThreadBinding {
    thread: String,
    #[serde(default)]
    pre_rotation_thread: Option<String>,
}

impl PendingCodexThreadBinding {
    fn committed_in_store(&self, stored_thread: Option<&str>) -> bool {
        stored_thread == Some(self.thread.as_str())
            && self.pre_rotation_thread.as_deref() != Some(self.thread.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct LaunchConfinement {
    fenced: bool,
    rollouts: crate::codex::CodexRolloutScope,
    #[serde(default)]
    awaits_new_thread: bool,
    #[serde(default)]
    resumed_thread: Option<String>,
    #[serde(default)]
    pending_binding: Option<PendingCodexThreadBinding>,
    #[serde(default)]
    turn_started: bool,
}

// #9062: check a daemon-owned launch record before abandoning a dead turn so a confirmed private binding is still sealed.
pub fn has_confirmed_private_codex_binding_in_launch_record(
    row: &crate::store::provider_turn_custody::ProviderTurnCustody,
    stored_thread: Option<&str>,
) -> Result<bool> {
    let Some(record) = read_launch_confinement(row)? else {
        return Ok(false);
    };
    if !record.rollouts.uses_private_home() {
        return Ok(false);
    }
    let bound = !record.awaits_new_thread
        && record
            .resumed_thread
            .as_deref()
            .is_some_and(|thread| stored_thread == Some(thread));
    let pending_committed = record.resumed_thread.is_none()
        && record
            .pending_binding
            .as_ref()
            .is_some_and(|pending| pending.committed_in_store(stored_thread));
    Ok(bound || pending_committed)
}

fn launch_confinement_path(spool: &Path, invocation: Uuid) -> Result<PathBuf> {
    rsid_core::turn_launch_record::launch_confinement_path(spool, invocation).ok_or_else(|| {
        DaemonError::Process("detached turn spool has no daemon turns directory".into())
    })
}

fn write_launch_confinement(
    spool: &Path,
    invocation: Uuid,
    record: &LaunchConfinement,
) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(launch_confinement_path(spool, invocation)?)?
        .write_all(&serde_json::to_vec(record)?)?;
    Ok(())
}

// #9053: persist post-handshake binding and turn latch in the daemon-owned launch record so adoption cannot reopen them from tampered stdout.
fn update_launch_confinement(
    spool: &Path,
    invocation: Uuid,
    mutate: impl FnOnce(&mut LaunchConfinement) -> bool,
) -> Result<()> {
    let path = launch_confinement_path(spool, invocation)?;
    let mut record: LaunchConfinement = match open_spool(&path) {
        Ok(file) => serde_json::from_reader(std::io::Read::take(file, 65537))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !mutate(&mut record) {
        return Ok(());
    }
    let dir = path.parent().ok_or_else(|| {
        DaemonError::Process("detached turn launch record has no parent directory".into())
    })?;
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut pending, &record)?;
    pending.as_file().sync_all()?;
    pending.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn read_launch_confinement(
    row: &crate::store::provider_turn_custody::ProviderTurnCustody,
) -> Result<Option<LaunchConfinement>> {
    match open_spool(&launch_confinement_path(&row.spool_dir, row.invocation_id)?) {
        Ok(file) => Ok(Some(serde_json::from_reader(std::io::Read::take(
            file, 65537,
        ))?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// #7744: the rollout scope comes from the daemon-owned launch record and the session row, never the spool.
fn adopted_rollout_scope(
    launch: Option<&LaunchConfinement>,
    mode: rsi_common::worker_fs_isolation::WorkerFsIsolationMode,
    sandbox_root: Option<&Path>,
) -> Result<crate::codex::CodexRolloutScope> {
    let fenced = mode == rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Enforce
        || launch.is_some_and(|launch| launch.fenced);
    if !fenced {
        return Ok(crate::codex::CodexRolloutScope::default());
    }
    let refused = || {
        DaemonError::Process(
            "fenced detached Codex turn has no rollout home inside its own sandbox's Codex home"
                .into(),
        )
    };
    let root = sandbox_root.ok_or_else(refused)?;
    let own = crate::worker_isolation::fenced_codex_home(root);
    if let Some(home) = launch.and_then(|launch| launch.rollouts.fenced_home()) {
        let canonical = std::fs::canonicalize(root)
            .ok()
            .map(|root| crate::worker_isolation::fenced_codex_home(&root));
        if home != own && canonical.as_deref() != Some(home) {
            return Err(refused());
        }
    }
    Ok(crate::codex::CodexRolloutScope::fenced(own))
}

pub(crate) fn decode_codex(
    event: StreamEvent,
    thread: &mut Option<String>,
    turn_started: &mut bool,
) -> StreamEvent {
    if matches!(
        event.event_type.as_str(),
        "parse_error" | "process_error" | "turn_spool_checkpoint"
    ) {
        return event;
    }
    let is_turn_started = event.event_type == "turn.started";
    let mut raw = event.data;
    raw["type"] = Value::String(event.event_type);
    crate::codex::map_codex_json_to_stream_event_latched(&raw, thread, turn_started).unwrap_or_else(
        || {
            if is_turn_started {
                StreamEvent {
                    event_type: "turn_spool_checkpoint".into(),
                    data: serde_json::json!({"provider_event_type": "turn.started"}),
                }
            } else {
                checkpoint()
            }
        },
    )
}

fn terminal_error(error: String) -> StreamEvent {
    StreamEvent {
        event_type: "process_error".into(),
        data: serde_json::json!({"error": error, "source": "stdout", "terminal": true, "error_class": "provider_output_read_error"}),
    }
}

pub fn lock_held(dir: &Path) -> Result<bool> {
    match probe_spool_lock(dir)? {
        SpoolLock::Held(_) => Ok(true),
        SpoolLock::Missing | SpoolLock::Free(_) => Ok(false),
        SpoolLock::Refused(error) => Err(error.into()),
    }
}

const OUTPUT_RECORD_MAX: u64 = 64 * 1024;
const EXIT_RECORD_MAX: u64 = 4096;
const UNTERMINATED_LINE_MAX: u64 = 32 * PROVIDER_MAX_LINE_BYTES as u64;

fn open_spool(path: &Path) -> std::io::Result<std::fs::File> {
    open_spool_file(std::fs::OpenOptions::new().read(true), path)
}

fn open_spool_stream(path: &Path) -> std::io::Result<tokio::fs::File> {
    open_spool(path).map(tokio::fs::File::from_std)
}

// #8880: an absent or unreadable diagnostic stays optional; a planted entry is a refusal.
fn optional_spool_stream(path: &Path) -> std::io::Result<Option<tokio::fs::File>> {
    match open_spool_stream(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Err(error),
        Err(_) => Ok(None),
    }
}

// #8894: a stat that follows links leaks one host-path bit per poll, so only a plain singly linked file counts as present.
fn spool_record_present(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&metadata) > 1 {
        return false;
    }
    metadata.is_file()
}

// #8880: reads at most `cap + 1` bytes, so the caller can refuse an oversized record.
fn read_spool_record(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(open_spool(path)?, cap + 1),
        &mut bytes,
    )?;
    Ok(bytes)
}

// #8880: `create_new` never writes through a planted link and `rename` replaces one.
fn replace_spool_file(temp: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    match std::fs::remove_file(temp) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(temp)?.write_all(bytes)?;
    std::fs::rename(temp, path)
}

#[cfg(target_os = "linux")]
fn pid_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

// #8894: the turn's launch environment is daemon-written, so a process carrying exactly this invocation id (same uid) belongs to the turn.
#[cfg(target_os = "linux")]
fn pid_carries_invocation(pid: u32, invocation: Uuid) -> bool {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    const ENVIRON_MAX: u64 = 2 * 1024 * 1024;
    let process = std::path::PathBuf::from(format!("/proc/{pid}"));
    let same_user =
        |own: std::io::Result<std::fs::Metadata>| match (std::fs::metadata(&process), own) {
            (Ok(process), Ok(own)) => process.uid() == own.uid(),
            _ => false,
        };
    if !same_user(std::fs::metadata("/proc/self")) {
        return false;
    }
    let Ok(file) = std::fs::File::open(process.join("environ")) else {
        return false;
    };
    let mut env = Vec::new();
    if file.take(ENVIRON_MAX + 1).read_to_end(&mut env).is_err() || env.len() as u64 > ENVIRON_MAX {
        return false;
    }
    let key = format!("{}=", rsi_common::identity::ENV_MODEL_INVOCATION_ID);
    let mut values = env
        .split(|byte| *byte == 0)
        .filter_map(|field| field.strip_prefix(key.as_bytes()));
    values.next() == Some(invocation.to_string().as_bytes()) && values.next().is_none()
}

#[cfg(not(target_os = "linux"))]
fn pid_carries_invocation(_pid: u32, _invocation: Uuid) -> bool {
    false
}

/// The kernel start time of `pid` in microseconds since the epoch
/// (`pbi_start`), the identity the cohort recovery proof compares an anchor
/// with (hub #6304). A zombie or unreadable process has none.
#[cfg(target_os = "macos")]
fn pid_start_time(pid: u32) -> Option<u64> {
    let snapshot = rsid_core::libproc_macos::process_snapshot(i32::try_from(pid).ok()?).ok()?;
    (!snapshot.zombie).then_some(snapshot.started_micros)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn pid_start_time(_pid: u32) -> Option<u64> {
    None
}

/// The signal fence's proof (hub #6325): `pid` is the recorded incarnation only
/// when a start time was recorded, the live read succeeds and both are equal.
/// A missing record, a failed read or a mismatch all hold (never signal an
/// unproven pid). `read_start_time` is injected so the decision is testable
/// without a live process; both platforms record the same unit the reader
/// returns (Linux clock ticks, macOS `pbi_start` microseconds).
///
/// The recorded value comes only from [`DetachedTurn::custody`], which reads
/// the live shim pid's own start time while the identity pid still matches
/// and fills a missing one at most once (hub #6336); nothing else records it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn pid_incarnation_proven(
    pid: u32,
    recorded: Option<u64>,
    read_start_time: impl FnOnce(u32) -> Option<u64>,
) -> bool {
    match (recorded, read_start_time(pid)) {
        (Some(recorded), Some(live)) => recorded == live,
        _ => false,
    }
}

const SHIM_SIGNAL_RETRIES: u32 = if cfg!(any(test, feature = "test-seam")) {
    25
} else {
    250
};
const SHIM_SIGNAL_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

#[derive(Default)]
struct StderrTail {
    position: u64,
    pending: Vec<u8>,
    /// Last cursor written to the spool; avoids rewriting it on every poll.
    stored: u64,
}

impl StderrTail {
    fn line(&mut self, decoder: &mut crate::codex::DetachedCodexDecoder) -> Option<StreamEvent> {
        match String::from_utf8(std::mem::take(&mut self.pending)) {
            Ok(line) => decoder.stderr_line(line.trim_end_matches('\r').to_string()),
            Err(error) => Some(crate::codex::detached_stderr_error(
                error.to_string(),
                "provider_output_read_error",
            )),
        }
    }
}

struct Frame {
    start: u64,
    end: u64,
    event: StreamEvent,
}

#[derive(Default)]
struct LineTail {
    offset: u64,
    start: u64,
    buffer: Vec<u8>,
    oversized: bool,
    /// #7473: agy stream-json lines are keyed by `event`, not `type`.
    agy: bool,
}

impl LineTail {
    fn has_partial(&self) -> bool {
        self.offset != self.start
    }
    fn push(&mut self, bytes: &[u8]) -> Vec<Frame> {
        let mut frames = Vec::new();
        for byte in bytes {
            self.offset += 1;
            if *byte != b'\n' {
                if self.buffer.len() < PROVIDER_MAX_LINE_BYTES {
                    self.buffer.push(*byte);
                } else {
                    self.oversized = true;
                }
                continue;
            }
            let event = if self.oversized {
                crate::provider::stdout_line_truncated_event(PROVIDER_MAX_LINE_BYTES)
            } else {
                let line = std::str::from_utf8(&self.buffer);
                if let Err(error) = line {
                    terminal_error(error.to_string())
                } else if line.unwrap().trim().is_empty() {
                    StreamEvent {
                        event_type: "turn_spool_checkpoint".into(),
                        data: serde_json::json!({}),
                    }
                } else {
                    let line = line.unwrap().trim_end_matches('\r');
                    if self.agy {
                        crate::agy::stream::raw_event(line)
                    } else {
                        serde_json::from_str::<StreamEvent>(line).unwrap_or_else(|error| StreamEvent {
                        event_type: "parse_error".into(),
                        data: serde_json::json!({"error": error.to_string(), "raw_line": line}),
                    })
                    }
                }
            };
            frames.push(Frame {
                start: self.start,
                end: self.offset,
                event,
            });
            self.start = self.offset;
            self.buffer.clear();
            self.oversized = false;
        }
        frames
    }
}

pub(super) fn wrap_command(inner: &Command, shim: &Path, spool_dir: &Path) -> Command {
    let source = inner.as_std();
    let mut command = Command::new(shim);
    command
        .arg("--spool-dir")
        .arg(spool_dir)
        .arg("--")
        .arg(source.get_program())
        .args(source.get_args());
    if let Some(dir) = source.get_current_dir() {
        command.current_dir(dir);
    }
    for (key, value) in source.get_envs() {
        match value {
            Some(value) => {
                command.env(key, value);
            }
            None => {
                command.env_remove(key);
            }
        }
    }
    command
}

#[cfg(test)]
mod tests;
