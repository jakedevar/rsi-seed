use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rsi_common::worker_fs_isolation::{LaunchRefusal, REASON_LOGIN_REFRESH_FAILED};
use rsid_leaf::worker_fs_isolation::state;

use super::*;
use crate::codex_live_catalog::StubCodex;
use crate::worker_isolation::claude_config::LOGIN_MIN_REMAINING;
use crate::worker_isolation::login_refresh::{LoginRefreshFailure, LoginRefreshOutcome};

const NOW_S: i64 = 1_795_000_000;
const NOW_MS: i64 = NOW_S * 1000;
const HOUR_S: i64 = 3600;
const LIFETIME_S: i64 = 10 * 24 * HOUR_S;

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn jwt(exp_s: Option<i64>, iat_s: Option<i64>) -> String {
    let claims = json!({"exp": exp_s, "iat": iat_s, "https://api.openai.com/auth": {"chatgpt_account_id": "acct-synthetic"}});
    format!(
        "{}.{}.synthetic-signature",
        b64(br#"{"alg":"none"}"#),
        b64(claims.to_string().as_bytes())
    )
}

fn chatgpt_login(exp_s: i64) -> String {
    json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": jwt(Some(exp_s), Some(exp_s - LIFETIME_S)),
            "access_token": jwt(Some(exp_s), Some(exp_s - LIFETIME_S)),
            "refresh_token": "synthetic-refresh",
            "account_id": "acct-synthetic",
        },
        "last_refresh": "2026-11-17T18:24:40Z",
    })
    .to_string()
}

struct Fixture {
    dir: tempfile::TempDir,
    login: CodexAuthFile,
}

impl Fixture {
    fn auth(&self) -> PathBuf {
        self.dir.path().join("codex-home").join(AUTH)
    }

    fn write(&self, contents: &str) {
        std::fs::write(self.auth(), contents).unwrap();
    }
}

fn fixture(exp_s: i64) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("codex-home");
    std::fs::create_dir_all(&home).unwrap();
    let fx = Fixture {
        login: CodexAuthFile::in_home(&home),
        dir,
    };
    fx.write(&chatgpt_login(exp_s));
    fx
}

fn access(exp_s: i64, trigger: Duration) -> Read {
    Read::Access(Token {
        expires_at_ms: exp_s * 1000,
        trigger,
    })
}

struct FakeCodex {
    runs: AtomicUsize,
    auth: PathBuf,
    renew_to: Option<i64>,
    result: RefreshRun,
}

#[async_trait::async_trait]
impl LoginRefreshRunner for FakeCodex {
    async fn run(&self) -> RefreshRun {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if let Some(exp_s) = self.renew_to {
            std::fs::write(&self.auth, chatgpt_login(exp_s)).unwrap();
        }
        self.result
    }
}

fn fake(fx: &Fixture, renew_to: Option<i64>, result: RefreshRun) -> Arc<FakeCodex> {
    Arc::new(FakeCodex {
        runs: AtomicUsize::new(0),
        auth: fx.auth(),
        renew_to,
        result,
    })
}

async fn tick(refresher: &LoginRefresher, fx: &Fixture) -> LoginRefreshOutcome {
    refresher
        .tick_with(&fx.login, &|| NOW_MS, Instant::now())
        .await
}

async fn recorded(refresher: &LoginRefresher, fx: &Fixture) -> LoginRefreshOutcome {
    refresher
        .tick_recorded(&fx.login, &|| NOW_MS, Instant::now())
        .await
}

fn held_codex_failure() -> Option<LaunchRefusal> {
    state::login_conditions()
        .into_iter()
        .find(|held| held.code == REASON_LOGIN_REFRESH_FAILED && held.provider == "Codex")
}

#[test]
fn the_trigger_is_a_quarter_of_the_lifetime_between_fifteen_minutes_and_a_day() {
    assert_eq!(
        trigger(NOW_S, Some(NOW_S - LIFETIME_S)),
        CODEX_REFRESH_TRIGGER_MAX
    );
    assert_eq!(
        trigger(NOW_S, Some(NOW_S - 8 * HOUR_S)),
        Duration::from_secs(2 * 3600)
    );
    assert_eq!(
        trigger(NOW_S, Some(NOW_S - HOUR_S)),
        CODEX_REFRESH_TRIGGER_MIN
    );
    assert_eq!(trigger(NOW_S, None), CODEX_REFRESH_TRIGGER_MAX);
    assert_eq!(trigger(NOW_S, Some(NOW_S + 1)), CODEX_REFRESH_TRIGGER_MAX);
    assert!(trigger(NOW_S, Some(NOW_S - 60)) > LOGIN_MIN_REMAINING);
}

#[test]
fn the_operator_file_yields_only_the_access_token_expiry() {
    let exp_s = NOW_S + 5 * 24 * HOUR_S;
    assert_eq!(
        classify(chatgpt_login(exp_s).as_bytes()),
        access(exp_s, CODEX_REFRESH_TRIGGER_MAX)
    );
    let api_key = json!({"OPENAI_API_KEY": "sk-synthetic", "tokens": null}).to_string();
    assert_eq!(classify(api_key.as_bytes()), Read::NoAccount);
    assert_eq!(classify(br#"{"auth_mode":"chatgpt"}"#), Read::NoAccount);
    assert_eq!(classify(b"{"), Read::Unreadable);
    let without_exp = json!({"tokens": {"access_token": jwt(None, Some(NOW_S))}}).to_string();
    assert_eq!(classify(without_exp.as_bytes()), Read::Unreadable);
    let opaque = json!({"tokens": {"access_token": "not-a-jwt"}}).to_string();
    assert_eq!(classify(opaque.as_bytes()), Read::Unreadable);

    let fx = fixture(exp_s);
    assert_eq!(fx.login.read(), access(exp_s, CODEX_REFRESH_TRIGGER_MAX));
    std::fs::remove_file(fx.auth()).unwrap();
    assert_eq!(fx.login.read(), Read::Unreadable);
    std::fs::create_dir(fx.auth()).unwrap();
    assert_eq!(fx.login.read(), Read::Unreadable);
}

#[tokio::test]
async fn a_codex_login_is_refreshed_inside_its_last_day_and_never_earlier() {
    let fx = fixture(NOW_S + 24 * HOUR_S + 1);
    let codex = fake(
        &fx,
        Some(NOW_S + LIFETIME_S),
        RefreshRun::Exited { code: None },
    );
    let refresher = LoginRefresher::new(RefreshedLogin::Codex, codex.clone(), Duration::ZERO);
    assert_eq!(tick(&refresher, &fx).await, LoginRefreshOutcome::NotDue);
    assert_eq!(codex.runs.load(Ordering::SeqCst), 0);
    for exp_s in [NOW_S + 24 * HOUR_S, NOW_S + 60, NOW_S - 1] {
        fx.write(&chatgpt_login(exp_s));
        assert_eq!(
            tick(&refresher, &fx).await,
            LoginRefreshOutcome::Refreshed {
                expires_at_ms: (NOW_S + LIFETIME_S) * 1000
            }
        );
    }
    assert_eq!(codex.runs.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn no_codex_account_login_starts_nothing() {
    for (contents, outcome) in [
        (
            json!({"OPENAI_API_KEY": "sk-synthetic"}).to_string(),
            LoginRefreshOutcome::NoAccountLogin,
        ),
        ("{".to_string(), LoginRefreshOutcome::NoLogin),
    ] {
        let fx = fixture(NOW_S);
        fx.write(&contents);
        let codex = fake(
            &fx,
            Some(NOW_S + LIFETIME_S),
            RefreshRun::Exited { code: None },
        );
        let refresher = LoginRefresher::new(RefreshedLogin::Codex, codex.clone(), Duration::ZERO);
        assert_eq!(tick(&refresher, &fx).await, outcome);
        assert_eq!(codex.runs.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn a_failed_codex_refresh_holds_its_own_condition_until_the_login_is_renewed() {
    let fx = fixture(NOW_S + HOUR_S);
    let failing = LoginRefresher::new(
        RefreshedLogin::Codex,
        fake(&fx, None, RefreshRun::Exited { code: None }),
        Duration::ZERO,
    );
    assert_eq!(
        recorded(&failing, &fx).await,
        LoginRefreshOutcome::Failed(LoginRefreshFailure::NotRenewed { exit_code: None })
    );
    let held = held_codex_failure().expect("the failed Codex run holds its condition");
    assert!(
        held.detail
            .starts_with("the daemon's run of the operator's codex CLI did not refresh its login (cause not_renewed)"),
        "{}",
        held.detail
    );
    assert!(held.detail.contains("expires in 3600s"), "{}", held.detail);
    assert!(
        held.detail.contains("run codex login on the host"),
        "{}",
        held.detail
    );
    let renewing = LoginRefresher::new(
        RefreshedLogin::Codex,
        fake(
            &fx,
            Some(NOW_S + LIFETIME_S),
            RefreshRun::Exited { code: None },
        ),
        Duration::ZERO,
    );
    assert!(matches!(
        recorded(&renewing, &fx).await,
        LoginRefreshOutcome::Refreshed { .. }
    ));
    assert_eq!(held_codex_failure(), None);
}

fn app_server_stub_then(fx: &Fixture, on_account_read: &str, on_eof: &str) -> StubCodex {
    let renewed = fx.dir.path().join("renewed.json");
    std::fs::write(&renewed, chatgpt_login(NOW_S + LIFETIME_S)).unwrap();
    let body = r#"d=$(dirname "$0")
    env | cut -d= -f1 >> "$d/env"
    while IFS= read -r line; do
      printf '%s\n' "$line" >> "$d/requests"
      case "$line" in
        *'"initialize"'*) echo '{"id":1,"result":{}}' ;;
        *'"account/read"'*) ON_ACCOUNT_READ ;;
      esac
    done
    ON_EOF"#
        .replace("ON_ACCOUNT_READ", on_account_read)
        .replace("ON_EOF", on_eof)
        .replace("RENEWED", &renewed.display().to_string())
        .replace("AUTH", &fx.auth().display().to_string());
    StubCodex::with_app_server(&body)
}

fn app_server_stub(fx: &Fixture, on_account_read: &str) -> StubCodex {
    app_server_stub_then(fx, on_account_read, ":")
}

fn enforced() -> bool {
    true
}

fn not_enforced() -> bool {
    false
}

fn own_flight() -> &'static AtomicBool {
    Box::leak(Box::new(AtomicBool::new(false)))
}

fn app_server_runner(fx: &Fixture, binary: PathBuf, timeout: Duration) -> AppServerRefreshRunner {
    AppServerRefreshRunner {
        binary: Some(binary),
        home: fx.dir.path().join("codex-home"),
        timeout,
        save_grace: Duration::from_secs(20),
        enforced,
        single_flight: own_flight(),
    }
}

fn refresher_with(runner: AppServerRefreshRunner) -> LoginRefresher {
    LoginRefresher::new(RefreshedLogin::Codex, Arc::new(runner), Duration::ZERO)
}

fn app_server_refresher(fx: &Fixture, binary: PathBuf, timeout: Duration) -> LoginRefresher {
    refresher_with(app_server_runner(fx, binary, timeout))
}

#[tokio::test]
async fn the_app_server_is_asked_for_a_forced_refresh_and_its_write_is_judged() {
    let fx = fixture(NOW_S + HOUR_S);
    let stub = app_server_stub(
        &fx,
        r#"cp "RENEWED" "AUTH"; echo '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'"#,
    );
    let refresher = app_server_refresher(&fx, stub.path(), Duration::from_secs(20));
    assert_eq!(
        tick(&refresher, &fx).await,
        LoginRefreshOutcome::Refreshed {
            expires_at_ms: (NOW_S + LIFETIME_S) * 1000
        }
    );
    assert_eq!(stub.probes(), 1);
    let requests = std::fs::read_to_string(stub.path().parent().unwrap().join("requests")).unwrap();
    let account_read: serde_json::Value = requests
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|message| message["method"] == "account/read")
        .expect("the refresher sent account/read");
    assert_eq!(account_read["params"]["refreshToken"], true);
}

#[test]
fn the_refresh_child_env_keeps_only_the_host_basics_and_pins_codex_home() {
    let daemon_env = [
        ("PATH", "/usr/bin"),
        ("HOME", "/home/operator"),
        ("LANG", "C.UTF-8"),
        ("TMPDIR", "/tmp/daemon"),
        ("CODEX_HOME", "/elsewhere"),
        ("CODEX_ACCESS_TOKEN", "synthetic-access"),
        (
            "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
            "http://127.0.0.1:9/refresh",
        ),
        ("OPENAI_API_KEY", "sk-synthetic"),
        ("ANTHROPIC_API_KEY", "synthetic"),
        ("AWS_SECRET_ACCESS_KEY", "synthetic"),
        ("SEED_SESSION_TOKEN", "synthetic"),
    ]
    .map(|(key, value)| (OsString::from(key), OsString::from(value)));
    let home = Path::new("/operator/.codex");
    let mut env: Vec<(String, String)> = child_env(daemon_env.clone(), home)
        .into_iter()
        .map(|(key, value)| (key.into_string().unwrap(), value.into_string().unwrap()))
        .collect();
    env.sort();
    assert_eq!(
        env,
        [
            ("CODEX_HOME", "/operator/.codex"),
            ("HOME", "/home/operator"),
            ("LANG", "C.UTF-8"),
            ("PATH", "/usr/bin"),
            ("TMPDIR", "/tmp/daemon"),
        ]
        .map(|(key, value)| (key.to_string(), value.to_string()))
    );
    let command = refresh_command(Path::new("/bin/codex"), home, daemon_env);
    let mut set: Vec<String> = command
        .as_std()
        .get_envs()
        .filter_map(|(key, value)| value.map(|_| key.to_string_lossy().into_owned()))
        .collect();
    set.sort();
    assert_eq!(set, ["CODEX_HOME", "HOME", "LANG", "PATH", "TMPDIR"]);
}

#[tokio::test]
async fn the_spawned_refresh_child_inherits_no_other_daemon_variable() {
    let fx = fixture(NOW_S + HOUR_S);
    let stub = app_server_stub(
        &fx,
        r#"echo '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'"#,
    );
    let _ = tick(
        &app_server_refresher(&fx, stub.path(), Duration::from_secs(20)),
        &fx,
    )
    .await;
    let env = std::fs::read_to_string(stub.path().parent().unwrap().join("env")).unwrap();
    let shell_own = ["PWD", "OLDPWD", "SHLVL", "_"];
    let unexpected: Vec<&str> = env
        .lines()
        .filter(|key| !CHILD_ENV.contains(key) && *key != CODEX_HOME && !shell_own.contains(key))
        .collect();
    assert!(unexpected.is_empty(), "{unexpected:?}");
    assert!(env.lines().any(|key| key == CODEX_HOME), "{env}");
}

struct HeldCodex {
    runs: AtomicUsize,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl LoginRefreshRunner for HeldCodex {
    async fn run(&self) -> RefreshRun {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.release.notified().await;
        RefreshRun::TimedOut
    }
}

#[tokio::test]
async fn a_hung_codex_refresh_runs_on_its_own_task_and_holds_no_other_refresh() {
    let fx = Arc::new(fixture(NOW_S + HOUR_S));
    let held = Arc::new(HeldCodex {
        runs: AtomicUsize::new(0),
        release: tokio::sync::Notify::new(),
    });
    let codex = Arc::new(LoginRefresher::new(
        RefreshedLogin::Codex,
        held.clone(),
        Duration::ZERO,
    ));
    let login = Arc::new(CodexAuthFile::in_home(&fx.dir.path().join("codex-home")));
    let task = tokio::spawn(refresh_loop(
        codex,
        login,
        enforced,
        Duration::from_millis(10),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while held.runs.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the Codex loop started its refresh");
    let other = fake(
        &fx,
        Some(NOW_S + LIFETIME_S),
        RefreshRun::Exited { code: None },
    );
    let claude = LoginRefresher::new(RefreshedLogin::Claude, other.clone(), Duration::ZERO);
    let outcome = tokio::time::timeout(Duration::from_secs(5), tick(&claude, &fx))
        .await
        .expect("the other refresher is not held by the hung Codex run");
    assert!(matches!(outcome, LoginRefreshOutcome::Refreshed { .. }));
    assert_eq!(other.runs.load(Ordering::SeqCst), 1);
    assert!(!task.is_finished());
    assert_eq!(held.runs.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn no_codex_refresh_starts_unless_the_live_mode_is_enforce() {
    let fx = fixture(NOW_S + HOUR_S);
    let codex = fake(
        &fx,
        Some(NOW_S + LIFETIME_S),
        RefreshRun::Exited { code: None },
    );
    let task = tokio::spawn(refresh_loop(
        Arc::new(LoginRefresher::new(
            RefreshedLogin::Codex,
            codex.clone(),
            Duration::ZERO,
        )),
        Arc::new(CodexAuthFile::in_home(&fx.dir.path().join("codex-home"))),
        not_enforced,
        Duration::from_millis(5),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    task.abort();
    assert_eq!(codex.runs.load(Ordering::SeqCst), 0);

    let stub = app_server_stub(&fx, r#"cp "RENEWED" "AUTH"; echo '{"id":2,"result":{}}'"#);
    let refresher = refresher_with(AppServerRefreshRunner {
        enforced: not_enforced,
        ..app_server_runner(&fx, stub.path(), Duration::from_secs(20))
    });
    assert_eq!(
        tick(&refresher, &fx).await,
        LoginRefreshOutcome::NotEnforced
    );
    assert_eq!(stub.probes(), 0);
    assert_eq!(
        fx.login.read(),
        access(NOW_S + HOUR_S, CODEX_REFRESH_TRIGGER_MAX)
    );
}

#[tokio::test]
async fn an_unreplaceable_login_store_or_a_refresh_in_flight_forces_no_exchange() {
    use std::os::unix::fs::PermissionsExt as _;
    let fx = fixture(NOW_S + HOUR_S);
    let stub = app_server_stub(&fx, r#"cp "RENEWED" "AUTH"; echo '{"id":2,"result":{}}'"#);
    let real = fx.dir.path().join("real-auth.json");
    std::fs::rename(fx.auth(), &real).unwrap();
    std::os::unix::fs::symlink(&real, fx.auth()).unwrap();
    assert_eq!(
        store_replaceable(&fx.auth()),
        Err(StoreRefusal::NotRegularFile)
    );
    let refresher = app_server_refresher(&fx, stub.path(), Duration::from_secs(20));
    assert_eq!(
        tick(&refresher, &fx).await,
        LoginRefreshOutcome::Failed(LoginRefreshFailure::StoreNotReplaceable)
    );
    std::fs::remove_file(fx.auth()).unwrap();
    std::fs::rename(&real, fx.auth()).unwrap();
    assert_eq!(store_replaceable(&fx.auth()), Ok(()));

    let home = fx.dir.path().join("codex-home");
    if !nix::unistd::geteuid().is_root() {
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert_eq!(
            store_replaceable(&fx.auth()),
            Err(StoreRefusal::DirectoryNotWritable)
        );
        assert_eq!(
            tick(&refresher, &fx).await,
            LoginRefreshOutcome::Failed(LoginRefreshFailure::StoreNotReplaceable)
        );
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let busy = own_flight();
    busy.store(true, Ordering::SeqCst);
    let second = refresher_with(AppServerRefreshRunner {
        single_flight: busy,
        ..app_server_runner(&fx, stub.path(), Duration::from_secs(20))
    });
    assert_eq!(tick(&second, &fx).await, LoginRefreshOutcome::InFlight);
    assert_eq!(stub.probes(), 0);
    assert_eq!(
        fx.login.read(),
        access(NOW_S + HOUR_S, CODEX_REFRESH_TRIGGER_MAX)
    );
}

#[tokio::test]
async fn an_answered_refresh_is_left_to_save_past_the_request_timeout() {
    let fx = fixture(NOW_S + HOUR_S);
    let stub = app_server_stub_then(
        &fx,
        r#"echo '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'"#,
        r#"sleep 2; cp "RENEWED" "AUTH""#,
    );
    let refresher = app_server_refresher(&fx, stub.path(), Duration::from_secs(1));
    assert_eq!(
        tick(&refresher, &fx).await,
        LoginRefreshOutcome::Refreshed {
            expires_at_ms: (NOW_S + LIFETIME_S) * 1000
        }
    );
}

#[test]
fn the_login_is_read_into_one_presized_buffer_and_only_its_claims_are_parsed() {
    let fx = fixture(NOW_S + HOUR_S);
    let len = usize::try_from(std::fs::metadata(fx.auth()).unwrap().len()).unwrap();
    let bytes = read_bounded(&fx.auth()).unwrap();
    assert_eq!((bytes.len(), bytes.capacity()), (len, len));
    let token = jwt(Some(NOW_S), Some(NOW_S - LIFETIME_S));
    let trailing = format!(r#"{{"tokens":{{"access_token":"{token}"}}}} trailing"#);
    assert_eq!(classify(trailing.as_bytes()), Read::Unreadable);
    let escaped = format!(
        r#"{{"tokens":{{"access_token":"{}"}}}}"#,
        token.replacen('.', "\\u002e", 1)
    );
    assert_eq!(classify(escaped.as_bytes()), Read::Unreadable);
    let plain = format!(
        r#"{{"tokens":{{"access_token":"{token}","refresh_token":"synthetic\nrefresh"}}}}"#
    );
    assert_eq!(
        classify(plain.as_bytes()),
        access(NOW_S, CODEX_REFRESH_TRIGGER_MAX)
    );
}

#[tokio::test]
async fn an_app_server_that_errors_or_hangs_or_is_missing_is_a_typed_failure() {
    let fx = fixture(NOW_S + HOUR_S);
    let erroring = app_server_stub(
        &fx,
        r#"echo '{"id":2,"error":{"code":-32603,"message":"refresh failed"}}'"#,
    );
    assert!(matches!(
        tick(
            &app_server_refresher(&fx, erroring.path(), Duration::from_secs(20)),
            &fx
        )
        .await,
        LoginRefreshOutcome::Failed(LoginRefreshFailure::NotRenewed { .. })
    ));
    let answering_without_renewal = app_server_stub(
        &fx,
        r#"echo '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'"#,
    );
    assert!(matches!(
        tick(
            &app_server_refresher(
                &fx,
                answering_without_renewal.path(),
                Duration::from_secs(20)
            ),
            &fx
        )
        .await,
        LoginRefreshOutcome::Failed(LoginRefreshFailure::NotRenewed { .. })
    ));
    let hanging = app_server_stub(&fx, "sleep 30");
    assert_eq!(
        tick(
            &app_server_refresher(&fx, hanging.path(), Duration::from_secs(1)),
            &fx
        )
        .await,
        LoginRefreshOutcome::Failed(LoginRefreshFailure::CliTimedOut)
    );
    let missing = fx.dir.path().join("no-such-codex");
    assert_eq!(
        tick(
            &app_server_refresher(&fx, missing, Duration::from_secs(20)),
            &fx
        )
        .await,
        LoginRefreshOutcome::Failed(LoginRefreshFailure::CliUnavailable)
    );
    assert_eq!(
        fx.login.read(),
        access(NOW_S + HOUR_S, CODEX_REFRESH_TRIGGER_MAX)
    );
}
