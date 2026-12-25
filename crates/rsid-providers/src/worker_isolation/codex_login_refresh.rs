// #7713: codex-cli 0.171 refreshes on its own only within 5 minutes of the access JWT exp, so the daemon forces one well before.
// #7756: an operator codex run that refreshes in the same instant can still trip "refresh token reused"; accepted, since the daemon refreshes 24 h ahead of the CLI's own 5-minute window.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use rsid_core::process_control::{
    BoundedLines, PROVIDER_MAX_LINE_BYTES, ProcessContainment, configure_tokio_process_group,
    terminate_process_group,
};
use serde_json::json;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use zeroize::Zeroizing;

use super::login_refresh::{
    LoginRefreshRunner, LoginRefresher, OperatorLogin, REFRESH_MIN_INTERVAL, Read, RefreshRun,
    RefreshedLogin, Token,
};
use crate::codex_live_catalog::{
    REASON_SPAWN_FAILED, REASON_TIMEOUT, response_for, rpc_error_reason, send,
};

pub const CODEX_REFRESH_TRIGGER_MAX: Duration = Duration::from_secs(24 * 60 * 60);
pub const CODEX_REFRESH_TRIGGER_MIN: Duration = Duration::from_secs(15 * 60);
pub const CODEX_REFRESH_TIMEOUT: Duration = Duration::from_secs(60);
pub const CODEX_REFRESH_SAVE_GRACE: Duration = Duration::from_secs(60);
const AUTH: &str = "auth.json";
const MAX_AUTH_BYTES: u64 = 1024 * 1024;
const CHILD_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
];
const CODEX_HOME: &str = "CODEX_HOME";

static DAEMON_REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub(crate) struct CodexAuthFile {
    home: PathBuf,
    path: PathBuf,
}

impl CodexAuthFile {
    pub(crate) fn in_home(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            path: home.join(AUTH),
        }
    }

    pub(crate) fn operator() -> Option<Self> {
        if cfg!(any(test, feature = "test-seam")) {
            return None;
        }
        rsid_ops::codex_home::codex_home_dir().map(|home| Self::in_home(&home))
    }
}

impl OperatorLogin for CodexAuthFile {
    fn read(&self) -> Read {
        read_bounded(&self.path).map_or(Read::Unreadable, |bytes| classify(&bytes))
    }
}

fn read_bounded(path: &Path) -> Option<Zeroizing<Vec<u8>>> {
    use std::io::Read as _;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
    }
    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_AUTH_BYTES {
        return None;
    }
    let mut bytes = Zeroizing::new(vec![0_u8; usize::try_from(metadata.len()).ok()?]);
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

#[derive(serde::Deserialize)]
struct AuthFile<'a> {
    #[serde(borrow)]
    tokens: Option<AuthTokens<'a>>,
}

#[derive(serde::Deserialize)]
struct AuthTokens<'a> {
    #[serde(borrow)]
    access_token: Option<&'a str>,
}

#[derive(serde::Deserialize)]
struct Claims {
    exp: Option<i64>,
    iat: Option<i64>,
}

fn claims(access_token: &str) -> Option<Claims> {
    let payload = access_token.split('.').nth(1)?.trim_end_matches('=');
    let mut decoded = Zeroizing::new(vec![0_u8; base64::decoded_len_estimate(payload.len())]);
    let len = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode_slice(payload, &mut decoded)
        .ok()?;
    serde_json::from_slice(decoded.get(..len)?).ok()
}

pub(crate) fn trigger(exp_s: i64, iat_s: Option<i64>) -> Duration {
    iat_s
        .and_then(|iat| u64::try_from(exp_s.checked_sub(iat)?).ok())
        .map_or(CODEX_REFRESH_TRIGGER_MAX, |lifetime_s| {
            (Duration::from_secs(lifetime_s) / 4)
                .clamp(CODEX_REFRESH_TRIGGER_MIN, CODEX_REFRESH_TRIGGER_MAX)
        })
}

pub(crate) fn classify(bytes: &[u8]) -> Read {
    let Ok(file) = serde_json::from_slice::<AuthFile<'_>>(bytes) else {
        return Read::Unreadable;
    };
    let Some(access_token) = file
        .tokens
        .and_then(|tokens| tokens.access_token)
        .filter(|token| !token.is_empty())
    else {
        return Read::NoAccount;
    };
    match claims(access_token) {
        Some(Claims {
            exp: Some(exp),
            iat,
        }) => exp
            .checked_mul(1000)
            .map_or(Read::Unreadable, |expires_at_ms| {
                Read::Access(Token {
                    expires_at_ms,
                    trigger: trigger(exp, iat),
                })
            }),
        _ => Read::Unreadable,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreRefusal {
    Missing,
    NotRegularFile,
    NotOwnedByDaemon,
    DirectoryNotWritable,
}

impl StoreRefusal {
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::Missing => "auth_file_missing",
            Self::NotRegularFile => "auth_file_not_regular",
            Self::NotOwnedByDaemon => "auth_file_not_owned_by_daemon_user",
            Self::DirectoryNotWritable => "codex_home_not_writable",
        }
    }
}

#[cfg(unix)]
pub(crate) fn store_replaceable(auth: &Path) -> Result<(), StoreRefusal> {
    use nix::unistd::AccessFlags;
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::symlink_metadata(auth).map_err(|_| StoreRefusal::Missing)?;
    if !metadata.file_type().is_file() {
        return Err(StoreRefusal::NotRegularFile);
    }
    if metadata.uid() != nix::unistd::geteuid().as_raw() {
        return Err(StoreRefusal::NotOwnedByDaemon);
    }
    let directory = auth.parent().ok_or(StoreRefusal::DirectoryNotWritable)?;
    nix::unistd::access(directory, AccessFlags::W_OK | AccessFlags::X_OK)
        .map_err(|_| StoreRefusal::DirectoryNotWritable)
}

#[cfg(not(unix))]
pub(crate) fn store_replaceable(auth: &Path) -> Result<(), StoreRefusal> {
    let metadata = std::fs::symlink_metadata(auth).map_err(|_| StoreRefusal::Missing)?;
    if !metadata.file_type().is_file() {
        return Err(StoreRefusal::NotRegularFile);
    }
    let directory = auth.parent().ok_or(StoreRefusal::DirectoryNotWritable)?;
    match std::fs::metadata(directory) {
        Ok(directory) if !directory.permissions().readonly() => Ok(()),
        _ => Err(StoreRefusal::DirectoryNotWritable),
    }
}

pub(crate) fn child_env(
    daemon_env: impl IntoIterator<Item = (OsString, OsString)>,
    codex_home: &Path,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = daemon_env
        .into_iter()
        .filter(|(key, _)| CHILD_ENV.iter().any(|kept| OsStr::new(kept) == key))
        .collect();
    env.push((CODEX_HOME.into(), codex_home.as_os_str().to_owned()));
    env
}

pub(crate) fn refresh_command(
    binary: &Path,
    codex_home: &Path,
    daemon_env: impl IntoIterator<Item = (OsString, OsString)>,
) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .envs(child_env(daemon_env, codex_home))
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

struct SingleFlight(&'static AtomicBool);

impl SingleFlight {
    fn acquire(flag: &'static AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for SingleFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

enum Answer {
    Refreshed,
    Refused(&'static str),
}

async fn drive_refresh(
    stdin: &mut ChildStdin,
    lines: &mut BoundedLines<ChildStdout>,
) -> Result<Answer, &'static str> {
    send(
        stdin,
        json!({
            "id": 1,
            "method": "initialize",
            "params": {"clientInfo": {"name": "rsid", "version": env!("CARGO_PKG_VERSION")}},
        }),
    )
    .await?;
    let init = response_for(lines, 1).await?;
    if let Some(error) = init.get("error") {
        return Err(rpc_error_reason(error));
    }
    send(stdin, json!({"method": "initialized"})).await?;
    send(
        stdin,
        json!({"id": 2, "method": "account/read", "params": {"refreshToken": true}}),
    )
    .await?;
    let account = response_for(lines, 2).await?;
    Ok(account.get("error").map_or(Answer::Refreshed, |error| {
        Answer::Refused(rpc_error_reason(error))
    }))
}

async fn exit_draining(
    child: &mut Child,
    lines: &mut BoundedLines<ChildStdout>,
) -> Option<std::process::ExitStatus> {
    let mut open = true;
    loop {
        tokio::select! {
            status = child.wait() => return status.ok(),
            line = lines.next_line(), if open => open = matches!(line, Ok(Some(_))),
        }
    }
}

async fn reap(child: &mut Child, pgid: Option<nix::unistd::Pid>) {
    if let Some(pgid) = pgid {
        terminate_process_group(pgid);
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

pub(crate) async fn run_app_server_refresh(
    mut command: Command,
    timeout: Duration,
    save_grace: Duration,
) -> RefreshRun {
    if configure_tokio_process_group(&mut command, ProcessContainment::Group).is_err() {
        return RefreshRun::Unavailable;
    }
    let Ok(mut child) = command.spawn() else {
        return RefreshRun::Unavailable;
    };
    let pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .map(nix::unistd::Pid::from_raw);
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        reap(&mut child, pgid).await;
        return RefreshRun::Unavailable;
    };
    let mut lines = BoundedLines::new(stdout, PROVIDER_MAX_LINE_BYTES);
    let answer = tokio::time::timeout(timeout, drive_refresh(&mut stdin, &mut lines))
        .await
        .unwrap_or(Err(REASON_TIMEOUT));
    drop(stdin);
    let answer = match answer {
        Ok(answer) => answer,
        Err(reason) => {
            reap(&mut child, pgid).await;
            return match reason {
                REASON_TIMEOUT => RefreshRun::TimedOut,
                REASON_SPAWN_FAILED => RefreshRun::Unavailable,
                _ => {
                    tracing::warn!(
                        reason,
                        "worker_fs_isolation: the Codex app-server ended before answering the login refresh"
                    );
                    RefreshRun::Exited { code: None }
                }
            };
        }
    };
    let status = tokio::time::timeout(save_grace, exit_draining(&mut child, &mut lines))
        .await
        .ok()
        .flatten();
    if status.is_none() {
        tracing::warn!(
            grace_s = save_grace.as_secs(),
            "worker_fs_isolation: the Codex app-server answered the login refresh but did not exit within its save grace"
        );
    }
    reap(&mut child, pgid).await;
    if let Answer::Refused(reason) = answer {
        tracing::warn!(
            reason,
            "worker_fs_isolation: the Codex app-server refused the login refresh"
        );
    }
    RefreshRun::Exited {
        code: status.and_then(|status| status.code()),
    }
}

struct AppServerRefreshRunner {
    binary: Option<PathBuf>,
    home: PathBuf,
    timeout: Duration,
    save_grace: Duration,
    enforced: fn() -> bool,
    single_flight: &'static AtomicBool,
}

impl AppServerRefreshRunner {
    fn for_home(home: PathBuf) -> Self {
        Self {
            binary: None,
            home,
            timeout: CODEX_REFRESH_TIMEOUT,
            save_grace: CODEX_REFRESH_SAVE_GRACE,
            enforced: enforced_now,
            single_flight: &DAEMON_REFRESH_IN_FLIGHT,
        }
    }
}

fn enforced_now() -> bool {
    super::mode() == WorkerFsIsolationMode::Enforce
}

#[async_trait::async_trait]
impl LoginRefreshRunner for AppServerRefreshRunner {
    async fn run(&self) -> RefreshRun {
        if crate::offline::is_offline() {
            return RefreshRun::Offline;
        }
        let Some(_flight) = SingleFlight::acquire(self.single_flight) else {
            return RefreshRun::Busy;
        };
        let binary = match &self.binary {
            Some(binary) => Some(binary.clone()),
            None => tokio::task::spawn_blocking(|| crate::provider_cli::resolve("codex"))
                .await
                .ok()
                .flatten(),
        };
        let Some(binary) = binary else {
            return RefreshRun::Unavailable;
        };
        if let Err(refusal) = store_replaceable(&self.home.join(AUTH)) {
            tracing::warn!(
                reason = refusal.reason(),
                "worker_fs_isolation: the operator's Codex login store cannot be replaced; no refresh was forced"
            );
            return RefreshRun::StoreNotReplaceable;
        }
        if !(self.enforced)() {
            return RefreshRun::NotEnforced;
        }
        let command = refresh_command(&binary, &self.home, rsi_common::identity::env_for_child());
        run_app_server_refresh(command, self.timeout, self.save_grace).await
    }
}

impl LoginRefresher {
    #[must_use]
    pub(crate) fn for_codex_home(home: PathBuf) -> Self {
        Self::new(
            RefreshedLogin::Codex,
            Arc::new(AppServerRefreshRunner::for_home(home)),
            REFRESH_MIN_INTERVAL,
        )
    }
}

pub(crate) async fn refresh_loop(
    refresher: Arc<LoginRefresher>,
    login: Arc<CodexAuthFile>,
    enforced: fn() -> bool,
    every: Duration,
) {
    loop {
        if enforced() {
            let _ = refresher.tick(login.as_ref()).await;
        }
        tokio::time::sleep(every).await;
    }
}

pub async fn run_codex_login_refresh_loop() {
    let Some(login) = CodexAuthFile::operator() else {
        return;
    };
    let refresher = Arc::new(LoginRefresher::for_codex_home(login.home.clone()));
    refresh_loop(
        refresher,
        Arc::new(login),
        enforced_now,
        super::login_copy::SWEEP_INTERVAL,
    )
    .await;
}

#[cfg(all(test, unix))]
#[path = "codex_login_refresh_tests.rs"]
mod tests;
