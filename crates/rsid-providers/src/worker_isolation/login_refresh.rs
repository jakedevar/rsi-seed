//! The daemon-side refresh of the operator's Claude login under `enforce`
//! (hub #6928).
//!
//! A fenced sandbox holds an access-only copy of the operator's login and
//! cannot refresh it, so once every Claude launch is fenced nothing else
//! would refresh the operator's own login. The login-copy loop therefore
//! asks the operator's own, unfenced `claude` CLI to do it: when the
//! operator's access token has [`REFRESH_TRIGGER`] or less left (or has
//! expired), the daemon starts one non-interactive run of the CLI
//! (`provider_login::CLAUDE_LOGIN_REFRESH_ARGS`, outside any fence, in the
//! status probe's environment), which refreshes the stored login through the
//! CLI's own OAuth code, lock and file write. RSI never performs the OAuth
//! refresh, never reads or passes the refresh token, and never writes the
//! operator's file; it only re-reads the login's `expiresAt` afterwards to
//! judge the outcome.
//!
//! Why the trigger sits at [`REFRESH_TRIGGER`] and not before the 6-minute
//! launch floor: the CLI (2.1.322, measured for hub #6928) refreshes only
//! when its token is within [`CLI_REFRESH_WINDOW`] of `expiresAt` and has no
//! public forced refresh, so a run earlier than that is a no-op.
//!
//! Bounds: at most one run in flight, at most one start per
//! [`REFRESH_MIN_INTERVAL`], each run bounded by the probe runner's own
//! timeout and process-group ownership, and no model request (the run's
//! environment, `provider_login::login_refresh_command`, hub #7015).
//! Consecutive failed runs back off (hub #7014): the first
//! [`REFRESH_FAST_ATTEMPTS`] keep the minimum interval (they fall before
//! expiry, where a renewal still saves running turns), then the interval
//! doubles up to [`REFRESH_MAX_INTERVAL`], so an unrenewable login (a
//! revoked refresh token, no network, a CLI that no longer refreshes this
//! way) starts the operator's CLI about twice an hour, not every 2 minutes.
//! A renewed login, a login that is no longer due, no Claude account login,
//! or an `expiresAt` the run did not write (the operator logged in again)
//! restores the fast cadence; an offline daemon starts nothing and does not
//! back off.
//!
//! Every outcome is typed ([`LoginRefreshOutcome`]); a failed run holds the
//! `worker_fs_isolation_login_refresh_failed` login condition (status
//! `login_conditions`, the `worker_fs_isolation_degraded` health condition)
//! with its cause, so it is never silent, also while backing off. The
//! refresher clears it once the login is renewed, no longer due, or there is
//! no Claude account login to refresh (hub #7013).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rsi_common::worker_fs_isolation::{LaunchRefusal, REASON_LOGIN_REFRESH_FAILED};
use rsid_leaf::worker_fs_isolation::state;

use super::claude_config::{self, Login, Master};

/// The CLI refreshes its stored login only when `now + 300 s >= expiresAt`
/// (Claude Code 2.1.322).
pub const CLI_REFRESH_WINDOW: Duration = Duration::from_secs(300);
/// The daemon starts a refresh run once the operator's token has this much
/// or less left: inside [`CLI_REFRESH_WINDOW`] with a margin for clock
/// reads, so the run is not a no-op.
pub const REFRESH_TRIGGER: Duration = Duration::from_secs(CLI_REFRESH_WINDOW.as_secs() - 10);
/// Least time between two refresh runs.
pub const REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(90);
/// Consecutive failed runs that keep the minimum interval before the
/// interval starts doubling (hub #7014).
pub const REFRESH_FAST_ATTEMPTS: u32 = 3;
/// The longest interval between two runs while failures continue.
pub const REFRESH_MAX_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// The daemon-private, empty working directory of a refresh run (below the
/// daemon data dir), so the run reads no project's files.
const REFRESH_CWD: &str = "claude-login-refresh";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshedLogin {
    Claude,
    Codex,
    Antigravity,
}

impl RefreshedLogin {
    #[must_use]
    pub const fn provider(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
        }
    }

    const fn remedy(self) -> &'static str {
        match self {
            Self::Claude => "run claude on the host to refresh it",
            Self::Codex => "run codex login on the host to sign in again",
            Self::Antigravity => "run agy on the host to sign in again",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) expires_at_ms: i64,
    pub(crate) trigger: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Read {
    Access(Token),
    NoAccount,
    Unreadable,
}

pub(crate) trait OperatorLogin: Sync {
    fn read(&self) -> Read;
}

impl OperatorLogin for Master {
    fn read(&self) -> Read {
        match self.login() {
            Ok(Login::Access { expires_at_ms, .. }) => Read::Access(Token {
                expires_at_ms,
                trigger: REFRESH_TRIGGER,
            }),
            Ok(Login::Absent) => Read::NoAccount,
            Ok(Login::Missing) | Err(_) => Read::Unreadable,
        }
    }
}

/// How one run of the operator's CLI ended. Carries no CLI output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshRun {
    Exited {
        code: Option<i32>,
    },
    TimedOut,
    /// The CLI could not be found or started.
    Unavailable,
    /// The daemon is offline (#130): nothing was started.
    Offline,
    NotEnforced,
    StoreNotReplaceable,
    Busy,
}

/// Runs the operator's CLI once; behind a trait so a test never starts a
/// real CLI.
#[async_trait::async_trait]
pub trait LoginRefreshRunner: Send + Sync {
    async fn run(&self) -> RefreshRun;
}

/// Production runner: `provider_login::run_claude_login_refresh`.
struct CliRefreshRunner {
    cwd: PathBuf,
}

pub(crate) fn prepare_refresh_cwd(cwd: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(cwd)
}

#[async_trait::async_trait]
impl LoginRefreshRunner for CliRefreshRunner {
    async fn run(&self) -> RefreshRun {
        if let Err(error) = prepare_refresh_cwd(&self.cwd) {
            tracing::warn!(%error, cwd = %self.cwd.display(), "worker_fs_isolation login refresh: no working directory");
            return RefreshRun::Unavailable;
        }
        use rsid_ops::provider_login::{ProbeRun, run_claude_login_refresh};
        match run_claude_login_refresh(&self.cwd).await {
            ProbeRun::Exited { code, .. } => RefreshRun::Exited { code },
            ProbeRun::TimedOut => RefreshRun::TimedOut,
            ProbeRun::Unavailable => RefreshRun::Unavailable,
            ProbeRun::Offline => RefreshRun::Offline,
        }
    }
}

/// Why a refresh run left the operator's login unrenewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginRefreshFailure {
    /// No `claude` CLI could be found or started.
    CliUnavailable,
    /// The run passed its timeout and was stopped.
    CliTimedOut,
    /// The daemon is offline; no run was started.
    Offline,
    /// The CLI ran but the login still expires within the trigger (a
    /// rejected or revoked refresh token, a network failure, a CLI that no
    /// longer refreshes this way).
    NotRenewed {
        exit_code: Option<i32>,
    },
    StoreNotReplaceable,
}

impl LoginRefreshFailure {
    /// The stable cause name in the condition detail.
    #[must_use]
    pub const fn cause(self) -> &'static str {
        match self {
            Self::CliUnavailable => "cli_unavailable",
            Self::CliTimedOut => "cli_timed_out",
            Self::Offline => "offline",
            Self::NotRenewed { .. } => "not_renewed",
            Self::StoreNotReplaceable => "store_not_replaceable",
        }
    }
}

impl LoginRefreshFailure {
    /// True when the failure counts toward the backoff: a run was started
    /// (or the CLI could not be), not an offline daemon that started nothing.
    const fn backs_off(self) -> bool {
        !matches!(self, Self::Offline)
    }
}

/// What one [`LoginRefresher::tick`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginRefreshOutcome {
    /// The operator's token has more than [`REFRESH_TRIGGER`] left.
    NotDue,
    /// The operator's credentials hold no Claude account login (an API-key
    /// operator, or one logged out): nothing to refresh, a settled state.
    NoAccountLogin,
    /// No readable login (a missing or unparseable file, possibly the
    /// operator's CLI replacing it; the sweep judges it).
    NoLogin,
    /// Another run is still in flight.
    InFlight,
    /// A run started less than the current interval ago: the minimum
    /// interval, or the backoff after consecutive failures (hub #7014).
    RateLimited,
    /// The login was renewed (by this run, or by the operator's CLI
    /// meanwhile); its new `expiresAt` (Unix ms).
    Refreshed {
        expires_at_ms: i64,
    },
    /// The run left the login unrenewed.
    Failed(LoginRefreshFailure),
    NotEnforced,
}

/// Clears the in-flight flag when a run ends, on every path.
struct InFlight<'a>(&'a AtomicBool);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// When the refresher may start its next run.
#[derive(Debug, Default)]
struct Cadence {
    /// When the last run started.
    last_start: Option<Instant>,
    /// Consecutive runs that left the login unrenewed (hub #7014).
    failures: u32,
    /// The `expiresAt` read right after the last failed run (`None` when it
    /// was unreadable). A different value read later was written by someone
    /// else (the operator logged in again) and resets the backoff.
    failed_expires_at: Option<i64>,
}

impl Cadence {
    fn reset(&mut self) {
        self.failures = 0;
        self.failed_expires_at = None;
    }
}

/// The least time between two starts after `failures` consecutive failed
/// runs: `min` for the first [`REFRESH_FAST_ATTEMPTS`], then doubling, at
/// most [`REFRESH_MAX_INTERVAL`] (never below `min`).
fn interval_after(min: Duration, failures: u32) -> Duration {
    if failures < REFRESH_FAST_ATTEMPTS {
        return min;
    }
    let doublings = (failures - REFRESH_FAST_ATTEMPTS + 1).min(16);
    min.saturating_mul(1 << doublings)
        .min(REFRESH_MAX_INTERVAL)
        .max(min)
}

/// The bounded refresher the login-copy loop drives.
pub struct LoginRefresher {
    login: RefreshedLogin,
    runner: Arc<dyn LoginRefreshRunner>,
    min_interval: Duration,
    in_flight: AtomicBool,
    cadence: Mutex<Cadence>,
}

impl LoginRefresher {
    #[must_use]
    pub fn new(
        login: RefreshedLogin,
        runner: Arc<dyn LoginRefreshRunner>,
        min_interval: Duration,
    ) -> Self {
        Self {
            login,
            runner,
            min_interval,
            in_flight: AtomicBool::new(false),
            cadence: Mutex::new(Cadence::default()),
        }
    }

    fn cadence(&self) -> std::sync::MutexGuard<'_, Cadence> {
        self.cadence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The refresher of this host: the operator's CLI, run from an empty dir
    /// below the daemon data dir.
    #[must_use]
    pub fn for_this_host() -> Self {
        let cwd = super::anchors()
            .map_or_else(std::env::temp_dir, |anchors| anchors.data_dir)
            .join(REFRESH_CWD);
        Self::new(
            RefreshedLogin::Claude,
            Arc::new(CliRefreshRunner { cwd }),
            REFRESH_MIN_INTERVAL,
        )
    }

    /// One check of the operator's login `master` at the current time:
    /// start the CLI when the login is due and the cadence allows it, hold
    /// the typed login condition when the run leaves it unrenewed, and clear
    /// it once the login is renewed, no longer due, or not an account login.
    pub(crate) async fn tick(&self, login: &dyn OperatorLogin) -> LoginRefreshOutcome {
        self.tick_recorded(login, &claude_config::now_ms, Instant::now())
            .await
    }

    /// [`Self::tick`] with injected wall (`now_ms`) and monotonic (`now`)
    /// clocks.
    pub(super) async fn tick_recorded(
        &self,
        login: &dyn OperatorLogin,
        now_ms: &(dyn Fn() -> i64 + Sync),
        now: Instant,
    ) -> LoginRefreshOutcome {
        let outcome = self.tick_with(login, now_ms, now).await;
        let provider = self.login.provider();
        match outcome {
            LoginRefreshOutcome::Failed(failure) => {
                record_failure(self.login, login, failure, now_ms());
            }
            LoginRefreshOutcome::Refreshed { expires_at_ms } => {
                state::clear_provider_login_condition(provider, REASON_LOGIN_REFRESH_FAILED);
                let remaining_s = (expires_at_ms - now_ms()) / 1000;
                tracing::info!(
                    provider,
                    remaining_s,
                    "worker_fs_isolation: the operator's CLI refreshed its login"
                );
            }
            LoginRefreshOutcome::NotDue | LoginRefreshOutcome::NoAccountLogin => {
                if state::clear_provider_login_condition(provider, REASON_LOGIN_REFRESH_FAILED) {
                    tracing::info!(
                        provider,
                        ?outcome,
                        "worker_fs_isolation: the operator's login no longer needs the daemon's refresh"
                    );
                }
            }
            LoginRefreshOutcome::NoLogin
            | LoginRefreshOutcome::InFlight
            | LoginRefreshOutcome::RateLimited
            | LoginRefreshOutcome::NotEnforced => {}
        }
        outcome
    }

    /// One check with injected clocks, recording nothing.
    pub(super) async fn tick_with(
        &self,
        login: &dyn OperatorLogin,
        now_ms: &(dyn Fn() -> i64 + Sync),
        now: Instant,
    ) -> LoginRefreshOutcome {
        let before = match login.read() {
            Read::Access(token) => token,
            Read::NoAccount => {
                self.cadence().reset();
                return LoginRefreshOutcome::NoAccountLogin;
            }
            Read::Unreadable => return LoginRefreshOutcome::NoLogin,
        };
        {
            let mut cadence = self.cadence();
            // hub #7014: an expiresAt the last failed run did not leave
            // behind was written by someone else (the operator logged in).
            if cadence
                .failed_expires_at
                .is_some_and(|failed| failed != before.expires_at_ms)
            {
                cadence.reset();
            }
            if !due(before, now_ms()) {
                cadence.reset();
                return LoginRefreshOutcome::NotDue;
            }
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return LoginRefreshOutcome::InFlight;
        }
        let _in_flight = InFlight(&self.in_flight);
        {
            let mut cadence = self.cadence();
            let interval = interval_after(self.min_interval, cadence.failures);
            if cadence
                .last_start
                .is_some_and(|at| now.saturating_duration_since(at) < interval)
            {
                return LoginRefreshOutcome::RateLimited;
            }
            cadence.last_start = Some(now);
        }
        let failure = match self.runner.run().await {
            RefreshRun::NotEnforced => return LoginRefreshOutcome::NotEnforced,
            RefreshRun::Busy => return LoginRefreshOutcome::InFlight,
            RefreshRun::Exited { code } => LoginRefreshFailure::NotRenewed { exit_code: code },
            RefreshRun::TimedOut => LoginRefreshFailure::CliTimedOut,
            RefreshRun::Unavailable => LoginRefreshFailure::CliUnavailable,
            RefreshRun::Offline => LoginRefreshFailure::Offline,
            RefreshRun::StoreNotReplaceable => LoginRefreshFailure::StoreNotReplaceable,
        };
        let after = match login.read() {
            Read::Access(after) => Some(after),
            Read::NoAccount | Read::Unreadable => None,
        };
        let mut cadence = self.cadence();
        match after {
            Some(after) if after.expires_at_ms > before.expires_at_ms && !due(after, now_ms()) => {
                cadence.reset();
                LoginRefreshOutcome::Refreshed {
                    expires_at_ms: after.expires_at_ms,
                }
            }
            _ => {
                if failure.backs_off() {
                    cadence.failures = cadence.failures.saturating_add(1);
                    cadence.failed_expires_at = after.map(|token| token.expires_at_ms);
                }
                LoginRefreshOutcome::Failed(failure)
            }
        }
    }
}

fn expires_at(login: &dyn OperatorLogin) -> Option<i64> {
    match login.read() {
        Read::Access(token) => Some(token.expires_at_ms),
        Read::NoAccount | Read::Unreadable => None,
    }
}

fn due(token: Token, now_ms: i64) -> bool {
    let trigger_ms = i64::try_from(token.trigger.as_millis()).unwrap_or(i64::MAX);
    token.expires_at_ms.saturating_sub(now_ms) <= trigger_ms
}

/// The condition detail of a failed run: the typed cause, the CLI's exit
/// code and the token's remaining lifetime; never a credential value.
fn failure_detail(
    login: RefreshedLogin,
    failure: LoginRefreshFailure,
    expires_at_ms: Option<i64>,
    now_ms: i64,
) -> String {
    let remaining = expires_at_ms.map_or_else(
        || "is unreadable".to_string(),
        |expires_at_ms| {
            let remaining_s = expires_at_ms.saturating_sub(now_ms) / 1000;
            if remaining_s <= 0 {
                "has expired".to_string()
            } else {
                format!("expires in {remaining_s}s")
            }
        },
    );
    let exit = match failure {
        LoginRefreshFailure::NotRenewed {
            exit_code: Some(code),
        } => format!(", exit code {code}"),
        _ => String::new(),
    };
    format!(
        "the daemon's run of the operator's {} CLI did not refresh its login (cause {}{exit}); the operator's access token {remaining}, fenced launches are refused within 6 minutes of expiry and running fenced turns lose their login at expiry; {}",
        login.provider().to_ascii_lowercase(),
        failure.cause(),
        login.remedy()
    )
}

fn record_failure(
    refreshed: RefreshedLogin,
    login: &dyn OperatorLogin,
    failure: LoginRefreshFailure,
    now_ms: i64,
) {
    let detail = failure_detail(refreshed, failure, expires_at(login), now_ms);
    tracing::warn!(
        provider = refreshed.provider(),
        cause = failure.cause(),
        %detail,
        "worker_fs_isolation login refresh failed"
    );
    state::record_login_condition(LaunchRefusal {
        at: super::now_rfc3339(),
        provider: refreshed.provider().into(),
        code: REASON_LOGIN_REFRESH_FAILED.into(),
        detail,
    });
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    impl LoginRefresher {
        /// [`LoginRefresher::tick`] with an injected wall clock, recording
        /// nothing.
        async fn tick_at(
            &self,
            master: &Master,
            now_ms: &(dyn Fn() -> i64 + Sync),
        ) -> LoginRefreshOutcome {
            self.tick_with(master, now_ms, Instant::now()).await
        }
    }
    use std::sync::atomic::AtomicUsize;

    const NOW: i64 = 10_000_000_000;

    fn login(access: &str, expires: i64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"synthetic-refresh","expiresAt":{expires}}}}}"#
        )
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        master: Master,
    }

    impl Fixture {
        fn credentials(&self) -> PathBuf {
            self.master.dir.join(claude_config::CREDENTIALS)
        }
    }

    /// A fake operator login in a temp dir (never the real `~/.claude`).
    fn fixture(expires: i64) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(home.join(".claude/.credentials.json"), login("a1", expires)).unwrap();
        Fixture {
            master: Master::resolve(&home, None),
            _dir: dir,
        }
    }

    /// A fake CLI: counts its runs and, when given a new expiry, rewrites
    /// the fake login as the real CLI's refresh would.
    struct FakeCli {
        runs: AtomicUsize,
        credentials: PathBuf,
        renew_to: Option<i64>,
        result: RefreshRun,
        gate: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait::async_trait]
    impl LoginRefreshRunner for FakeCli {
        async fn run(&self) -> RefreshRun {
            self.runs.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            if let Some(expires) = self.renew_to {
                std::fs::write(&self.credentials, login("renewed", expires)).unwrap();
            }
            self.result
        }
    }

    fn fake(fx: &Fixture, renew_to: Option<i64>, result: RefreshRun) -> Arc<FakeCli> {
        Arc::new(FakeCli {
            runs: AtomicUsize::new(0),
            credentials: fx.credentials(),
            renew_to,
            result,
            gate: None,
        })
    }

    fn trigger_ms() -> i64 {
        i64::try_from(REFRESH_TRIGGER.as_millis()).unwrap()
    }

    const EIGHT_HOURS: i64 = 8 * 3600 * 1000;

    /// A token with more than the trigger left starts nothing; one inside
    /// the trigger (and an expired one) starts the CLI once, and its renewed
    /// login reads as refreshed.
    #[tokio::test]
    async fn a_due_login_runs_the_cli_and_a_fresh_one_does_not() {
        let fx = fixture(NOW + trigger_ms() + 1);
        let cli = fake(
            &fx,
            Some(NOW + EIGHT_HOURS),
            RefreshRun::Exited { code: Some(0) },
        );
        let refresher = LoginRefresher::new(RefreshedLogin::Claude, cli.clone(), Duration::ZERO);
        let now = || NOW;
        assert_eq!(
            refresher.tick_at(&fx.master, &now).await,
            LoginRefreshOutcome::NotDue
        );
        assert_eq!(cli.runs.load(Ordering::SeqCst), 0);
        for expires in [NOW + trigger_ms(), NOW - 1] {
            std::fs::write(fx.credentials(), login("a1", expires)).unwrap();
            assert_eq!(
                refresher.tick_at(&fx.master, &now).await,
                LoginRefreshOutcome::Refreshed {
                    expires_at_ms: NOW + EIGHT_HOURS
                }
            );
        }
        assert_eq!(cli.runs.load(Ordering::SeqCst), 2);
        // The refresher never writes the operator's file itself: only the
        // (fake) CLI did, and the refresh token is the CLI's own.
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fx.credentials()).unwrap()).unwrap();
        assert_eq!(value["claudeAiOauth"]["accessToken"], "renewed");
        assert_eq!(value["claudeAiOauth"]["refreshToken"], "synthetic-refresh");
    }

    /// Every run that leaves the login unrenewed is a typed failure.
    #[tokio::test]
    async fn an_unrenewed_login_is_a_typed_failure() {
        let now = || NOW;
        for (run, failure) in [
            (
                RefreshRun::Exited { code: Some(1) },
                LoginRefreshFailure::NotRenewed { exit_code: Some(1) },
            ),
            (RefreshRun::TimedOut, LoginRefreshFailure::CliTimedOut),
            (RefreshRun::Unavailable, LoginRefreshFailure::CliUnavailable),
            (RefreshRun::Offline, LoginRefreshFailure::Offline),
        ] {
            let fx = fixture(NOW + 60_000);
            let refresher =
                LoginRefresher::new(RefreshedLogin::Claude, fake(&fx, None, run), Duration::ZERO);
            assert_eq!(
                refresher.tick_at(&fx.master, &now).await,
                LoginRefreshOutcome::Failed(failure)
            );
        }
        // A CLI that wrote a token still inside the trigger did not renew it.
        let fx = fixture(NOW + 60_000);
        let refresher = LoginRefresher::new(
            RefreshedLogin::Claude,
            fake(
                &fx,
                Some(NOW + 120_000),
                RefreshRun::Exited { code: Some(0) },
            ),
            Duration::ZERO,
        );
        assert_eq!(
            refresher.tick_at(&fx.master, &now).await,
            LoginRefreshOutcome::Failed(LoginRefreshFailure::NotRenewed { exit_code: Some(0) })
        );
    }

    /// No readable login (missing, unparseable) or no Claude account login
    /// at all: the CLI is not started.
    #[tokio::test]
    async fn no_readable_login_starts_nothing() {
        let now = || NOW;
        for (contents, outcome) in [
            (None, LoginRefreshOutcome::NoLogin),
            (Some("{"), LoginRefreshOutcome::NoLogin),
            (
                Some(r#"{"mcpOAuth":{}}"#),
                LoginRefreshOutcome::NoAccountLogin,
            ),
        ] {
            let fx = fixture(NOW);
            match contents {
                Some(text) => std::fs::write(fx.credentials(), text).unwrap(),
                None => std::fs::remove_file(fx.credentials()).unwrap(),
            }
            let cli = fake(
                &fx,
                Some(NOW + EIGHT_HOURS),
                RefreshRun::Exited { code: Some(0) },
            );
            let refresher =
                LoginRefresher::new(RefreshedLogin::Claude, cli.clone(), Duration::ZERO);
            assert_eq!(refresher.tick_at(&fx.master, &now).await, outcome);
            assert_eq!(cli.runs.load(Ordering::SeqCst), 0);
        }
    }

    /// The ticks (one per minute, as the login-copy loop runs) at which a
    /// refresher whose CLI never renews the login starts a run.
    async fn start_ticks(
        refresher: &LoginRefresher,
        cli: &FakeCli,
        master: &Master,
        base: Instant,
        ticks: std::ops::Range<u64>,
    ) -> Vec<u64> {
        let mut started = Vec::new();
        for tick in ticks {
            let runs = cli.runs.load(Ordering::SeqCst);
            let now_ms = NOW + i64::try_from(tick).unwrap() * 60_000;
            let outcome = refresher
                .tick_with(master, &|| now_ms, base + Duration::from_secs(tick * 60))
                .await;
            if cli.runs.load(Ordering::SeqCst) > runs {
                assert!(
                    matches!(outcome, LoginRefreshOutcome::Failed(_)),
                    "{outcome:?}"
                );
                started.push(tick);
            } else {
                assert_eq!(outcome, LoginRefreshOutcome::RateLimited, "tick {tick}");
            }
        }
        started
    }

    /// The backoff schedule (hub #7014): three starts at the minimum
    /// interval, then doubling, capped at 30 minutes.
    #[test]
    fn the_interval_backs_off_after_three_failures_up_to_thirty_minutes() {
        let schedule: Vec<u64> = (0..10)
            .map(|failures| interval_after(REFRESH_MIN_INTERVAL, failures).as_secs())
            .collect();
        assert_eq!(
            schedule,
            vec![90, 90, 90, 180, 360, 720, 1440, 1800, 1800, 1800]
        );
        assert_eq!(interval_after(Duration::ZERO, 9), Duration::ZERO);
        assert_eq!(
            interval_after(REFRESH_MIN_INTERVAL, u32::MAX),
            REFRESH_MAX_INTERVAL
        );
    }

    /// Hub #7014: with a login that is never renewed, two hours of
    /// one-minute ticks start 9 runs (60 without the backoff); the first
    /// three keep the fast cadence. An `expiresAt` the run did not write
    /// (the operator logged in again) restores the fast cadence at once.
    #[tokio::test]
    async fn consecutive_failures_back_off_and_a_new_login_restores_the_fast_cadence() {
        let fx = fixture(NOW + 60_000);
        let cli = fake(&fx, None, RefreshRun::Exited { code: Some(1) });
        let refresher =
            LoginRefresher::new(RefreshedLogin::Claude, cli.clone(), REFRESH_MIN_INTERVAL);
        let base = Instant::now();
        let started = start_ticks(&refresher, &cli, &fx.master, base, 0..120).await;
        assert_eq!(started, vec![0, 2, 4, 7, 13, 25, 49, 79, 109]);
        // Two minutes after the last start the 30-minute backoff holds...
        let late = NOW + 111 * 60_000;
        assert_eq!(
            refresher
                .tick_with(&fx.master, &|| late, base + Duration::from_secs(111 * 60))
                .await,
            LoginRefreshOutcome::RateLimited
        );
        // ...until the operator's file holds a token the run did not write
        // (still due here, so the fast cadence starts a run at once).
        std::fs::write(fx.credentials(), login("relogin", late + 60_000)).unwrap();
        let started = start_ticks(&refresher, &cli, &fx.master, base, 112..117).await;
        assert_eq!(started, vec![112, 114, 116]);
    }

    /// An offline daemon starts nothing, so it does not back off: the
    /// refresh resumes at the fast cadence once the daemon is online.
    #[tokio::test]
    async fn an_offline_daemon_does_not_back_off() {
        let fx = fixture(NOW + 60_000);
        let cli = fake(&fx, None, RefreshRun::Offline);
        let refresher =
            LoginRefresher::new(RefreshedLogin::Claude, cli.clone(), REFRESH_MIN_INTERVAL);
        let started = start_ticks(&refresher, &cli, &fx.master, Instant::now(), 0..30).await;
        assert_eq!(started, (0..30).step_by(2).collect::<Vec<_>>());
    }

    fn held_refresh_failure() -> Option<LaunchRefusal> {
        state::login_conditions()
            .into_iter()
            .find(|held| held.code == REASON_LOGIN_REFRESH_FAILED && held.provider == "Claude")
    }

    /// One recording tick at [`NOW`].
    async fn recorded(refresher: &LoginRefresher, master: &Master) -> LoginRefreshOutcome {
        refresher
            .tick_recorded(master, &|| NOW, Instant::now())
            .await
    }

    /// Hub #7013: a failed run holds `login_refresh_failed` in the login
    /// slot (never as a refused launch); a run that renews the login clears
    /// it, and so does a login that is no longer due or no account login at
    /// all. (A green canary does not: `rsid_leaf`'s state test.) The only
    /// test here that records into the process-wide login slot.
    #[tokio::test]
    async fn a_failed_refresh_holds_its_condition_until_the_login_needs_no_refresh() {
        let fx = fixture(NOW + 60_000);
        let failing = LoginRefresher::new(
            RefreshedLogin::Claude,
            fake(&fx, None, RefreshRun::Exited { code: Some(1) }),
            Duration::ZERO,
        );
        let renewing = LoginRefresher::new(
            RefreshedLogin::Claude,
            fake(
                &fx,
                Some(NOW + EIGHT_HOURS),
                RefreshRun::Exited { code: Some(0) },
            ),
            Duration::ZERO,
        );
        assert!(matches!(
            recorded(&failing, &fx.master).await,
            LoginRefreshOutcome::Failed(LoginRefreshFailure::NotRenewed { .. })
        ));
        let held = held_refresh_failure().expect("the failed run holds its condition");
        assert_eq!(held.provider, "Claude");
        assert!(
            held.detail.contains("cause not_renewed, exit code 1"),
            "{}",
            held.detail
        );
        // The next tick renews the login and clears it.
        assert_eq!(
            recorded(&renewing, &fx.master).await,
            LoginRefreshOutcome::Refreshed {
                expires_at_ms: NOW + EIGHT_HOURS
            }
        );
        assert_eq!(held_refresh_failure(), None);
        // Renewed by someone else meanwhile: no longer due, cleared.
        std::fs::write(fx.credentials(), login("a1", NOW + 60_000)).unwrap();
        assert!(matches!(
            recorded(&failing, &fx.master).await,
            LoginRefreshOutcome::Failed(_)
        ));
        assert!(held_refresh_failure().is_some());
        std::fs::write(fx.credentials(), login("a2", NOW + EIGHT_HOURS)).unwrap();
        assert_eq!(
            recorded(&failing, &fx.master).await,
            LoginRefreshOutcome::NotDue
        );
        assert_eq!(held_refresh_failure(), None);
        // No Claude account login left to refresh: cleared too.
        std::fs::write(fx.credentials(), login("a1", NOW + 60_000)).unwrap();
        assert!(matches!(
            recorded(&failing, &fx.master).await,
            LoginRefreshOutcome::Failed(_)
        ));
        std::fs::write(fx.credentials(), r#"{"mcpOAuth":{}}"#).unwrap();
        assert_eq!(
            recorded(&failing, &fx.master).await,
            LoginRefreshOutcome::NoAccountLogin
        );
        assert_eq!(held_refresh_failure(), None);
    }

    /// At most one start per minimum interval.
    #[tokio::test]
    async fn runs_are_rate_limited() {
        let fx = fixture(NOW + 60_000);
        let cli = fake(&fx, None, RefreshRun::Exited { code: Some(1) });
        let refresher = LoginRefresher::new(
            RefreshedLogin::Claude,
            cli.clone(),
            Duration::from_secs(3600),
        );
        let now = || NOW;
        assert!(matches!(
            refresher.tick_at(&fx.master, &now).await,
            LoginRefreshOutcome::Failed(_)
        ));
        assert_eq!(
            refresher.tick_at(&fx.master, &now).await,
            LoginRefreshOutcome::RateLimited
        );
        assert_eq!(cli.runs.load(Ordering::SeqCst), 1);
    }

    /// A second tick while a run is in flight starts nothing.
    #[tokio::test]
    async fn at_most_one_run_is_in_flight() {
        let fx = fixture(NOW + 60_000);
        let gate = Arc::new(tokio::sync::Notify::new());
        let cli = Arc::new(FakeCli {
            runs: AtomicUsize::new(0),
            credentials: fx.credentials(),
            renew_to: Some(NOW + EIGHT_HOURS),
            result: RefreshRun::Exited { code: Some(0) },
            gate: Some(gate.clone()),
        });
        let refresher = Arc::new(LoginRefresher::new(
            RefreshedLogin::Claude,
            cli.clone(),
            Duration::ZERO,
        ));
        let master = fx.master.clone();
        let first = {
            let refresher = refresher.clone();
            tokio::spawn(async move { refresher.tick_at(&master, &|| NOW).await })
        };
        while cli.runs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            refresher.tick_at(&fx.master, &|| NOW).await,
            LoginRefreshOutcome::InFlight
        );
        gate.notify_one();
        assert_eq!(
            first.await.unwrap(),
            LoginRefreshOutcome::Refreshed {
                expires_at_ms: NOW + EIGHT_HOURS
            }
        );
        assert_eq!(cli.runs.load(Ordering::SeqCst), 1);
        // The flag is cleared once the run ends: a new run starts (its gate
        // opened in advance, so the fake CLI does not wait).
        std::fs::write(fx.credentials(), login("a1", NOW + 60_000)).unwrap();
        gate.notify_one();
        assert!(matches!(
            refresher.tick_at(&fx.master, &|| NOW).await,
            LoginRefreshOutcome::Refreshed { .. }
        ));
    }

    /// The failure condition names its typed cause and the token's state.
    #[test]
    fn the_failure_detail_names_the_cause_and_the_remaining_lifetime() {
        let detail = failure_detail(
            RefreshedLogin::Claude,
            LoginRefreshFailure::NotRenewed { exit_code: Some(1) },
            Some(NOW + 61_000),
            NOW,
        );
        assert!(
            detail.contains("cause not_renewed, exit code 1"),
            "{detail}"
        );
        assert!(detail.contains("expires in 61s"), "{detail}");
        let detail = failure_detail(
            RefreshedLogin::Claude,
            LoginRefreshFailure::CliUnavailable,
            Some(NOW - 1),
            NOW,
        );
        assert!(detail.contains("cause cli_unavailable)"), "{detail}");
        assert!(detail.contains("has expired"), "{detail}");
        assert!(
            failure_detail(
                RefreshedLogin::Claude,
                LoginRefreshFailure::Offline,
                None,
                NOW
            )
            .contains("is unreadable")
        );
    }
}
