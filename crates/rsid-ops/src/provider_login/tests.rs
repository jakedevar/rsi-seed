//! Tests of the provider CLI login probes (#2753). The CLIs are stub scripts:
//! no real `claude` or `codex` ever starts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::os::unix::fs::PermissionsExt;

/// Account text a real CLI prints; none of it may reach a record or a log.
const CANARY_EMAIL: &str = "operator-canary@example.test";
const CANARY_ORG: &str = "Canary Org Ltd";
const CANARY_DIR: &str = "/home/canary/.claude";

fn stub(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn service(
    claude: Option<PathBuf>,
    codex: Option<PathBuf>,
    timeout: Duration,
) -> ProviderLoginService {
    let mut binaries = HashMap::new();
    if let Some(path) = claude {
        binaries.insert(LoginProvider::Claude, path);
    }
    if let Some(path) = codex {
        binaries.insert(LoginProvider::Codex, path);
    }
    ProviderLoginService::new(
        Arc::new(CliLoginRunner::with_binaries(binaries, timeout)),
        Duration::from_secs(60),
    )
}

fn claude_status_body(logged_in: bool, method: &str) -> String {
    format!(
        "echo '{{\"loggedIn\":{logged_in},\"authMethod\":\"{method}\",\"email\":\"{CANARY_EMAIL}\",\"orgName\":\"{CANARY_ORG}\",\"configDir\":\"{CANARY_DIR}\"}}'"
    )
}

#[tokio::test]
async fn codex_exit_1_is_logged_out_and_refuses_the_launch_with_the_host_side_fix() {
    let dir = tempfile::tempdir().unwrap();
    let codex = stub(dir.path(), "codex", "echo 'Not logged in' >&2\nexit 1");
    let service = service(None, Some(codex), Duration::from_secs(5));

    let login = service.refresh(LoginProvider::Codex).await;
    assert_eq!(login.state, ProviderLoginState::LoggedOut);
    assert_eq!(login.method, ProviderLoginMethod::None);
    assert!(login.checked_at.is_some());

    let refusal = service.launch_refusal(LoginProvider::Codex).await.unwrap();
    assert!(refusal.starts_with("provider_login_required:"), "{refusal}");
    assert!(refusal.contains("`codex login`"), "{refusal}");
    // Claude was never probed: unknown admits.
    assert_eq!(service.launch_refusal(LoginProvider::Claude).await, None);
}

#[tokio::test]
async fn cached_launch_refusal_requires_a_fresh_logout_8084() {
    let dir = tempfile::tempdir().unwrap();
    let codex = stub(dir.path(), "codex", "echo 'Not logged in' >&2\nexit 1");
    let service = service(None, Some(codex), Duration::from_secs(5));
    let provider = LoginProvider::Codex;
    assert_eq!(service.cached_launch_refusal(provider), None);
    assert_eq!(
        service.refresh(provider).await.state,
        ProviderLoginState::LoggedOut
    );
    assert_eq!(
        service.cached_launch_refusal(provider),
        Some(login_required_message(provider.name()))
    );
    service.slots()[provider.index()]
        .record
        .as_mut()
        .unwrap()
        .probed -= service.ttl;
    assert_eq!(service.cached_launch_refusal(provider), None);
    assert_eq!(
        service
            .probes_started
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn codex_exit_0_is_logged_in_and_admits() {
    let dir = tempfile::tempdir().unwrap();
    let codex = stub(dir.path(), "codex", "echo 'Logged in using ChatGPT'");
    let service = service(None, Some(codex), Duration::from_secs(5));
    let login = service.refresh(LoginProvider::Codex).await;
    assert_eq!(login.state, ProviderLoginState::LoggedIn);
    assert_eq!(login.method, ProviderLoginMethod::Chatgpt);
    assert_eq!(service.launch_refusal(LoginProvider::Codex).await, None);
}

#[tokio::test]
async fn a_probe_that_times_out_is_unknown_and_never_refuses_a_launch() {
    let dir = tempfile::tempdir().unwrap();
    let codex = stub(dir.path(), "codex", "exec sleep 30");
    let service = service(None, Some(codex), Duration::from_millis(300));
    let started = Instant::now();
    let login = service.refresh(LoginProvider::Codex).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(login.state, ProviderLoginState::Unknown);
    assert_eq!(service.launch_refusal(LoginProvider::Codex).await, None);
}

#[tokio::test]
async fn a_missing_cli_and_unreadable_output_are_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let broken = stub(
        dir.path(),
        "claude",
        "echo 'something else entirely'\nexit 7",
    );
    let service = service(Some(broken), None, Duration::from_secs(5));
    assert_eq!(
        service.refresh(LoginProvider::Claude).await.state,
        ProviderLoginState::Unknown
    );
    // No codex binary configured at all.
    assert_eq!(
        service.refresh(LoginProvider::Codex).await.state,
        ProviderLoginState::Unknown
    );
    // A Codex exit 1 that printed something other than "not logged in" is a
    // different failure, not a logout.
    let other = stub(
        dir.path(),
        "codex",
        "echo 'config.toml: parse error' >&2\nexit 1",
    );
    let service = service_for_codex(other);
    assert_eq!(
        service.refresh(LoginProvider::Codex).await.state,
        ProviderLoginState::Unknown
    );
}

fn service_for_codex(codex: PathBuf) -> ProviderLoginService {
    service(None, Some(codex), Duration::from_secs(5))
}

#[tokio::test]
async fn claude_auth_status_json_maps_to_state_and_the_closed_method() {
    let dir = tempfile::tempdir().unwrap();
    let out = stub(
        dir.path(),
        "claude-out",
        &format!("{}\nexit 1", claude_status_body(false, "none")),
    );
    let service_out = service(Some(out), None, Duration::from_secs(5));
    let login = service_out.refresh(LoginProvider::Claude).await;
    assert_eq!(login.state, ProviderLoginState::LoggedOut);
    assert_eq!(login.method, ProviderLoginMethod::None);
    let refusal = service_out
        .launch_refusal(LoginProvider::Claude)
        .await
        .unwrap();
    assert!(refusal.contains("`claude auth login`"), "{refusal}");

    for (wire, method) in [
        ("claude.ai", ProviderLoginMethod::ClaudeAi),
        ("oauth_token", ProviderLoginMethod::OauthToken),
        ("api_key", ProviderLoginMethod::ApiKey),
        ("api_key_helper", ProviderLoginMethod::ApiKeyHelper),
        ("third_party", ProviderLoginMethod::ThirdParty),
        ("a-method-from-the-future", ProviderLoginMethod::Unknown),
    ] {
        let cli = stub(dir.path(), "claude-in", &claude_status_body(true, wire));
        let service = service(Some(cli), None, Duration::from_secs(5));
        let login = service.refresh(LoginProvider::Claude).await;
        assert_eq!(login.state, ProviderLoginState::LoggedIn, "{wire}");
        assert_eq!(login.method, method, "{wire}");
        assert_eq!(service.launch_refusal(LoginProvider::Claude).await, None);
    }
}

/// The record that is stored and served holds the state, the method and the
/// check time, and nothing else the CLI printed; the log names the same three
/// facts and none of the account text.
#[tokio::test]
async fn the_served_record_and_the_log_carry_only_state_method_and_time() {
    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let logs = LogBuffer::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = rsid_core::test_tracing::set_default(subscriber);

    let dir = tempfile::tempdir().unwrap();
    let claude = stub(
        dir.path(),
        "claude",
        &format!("{}\nexit 1", claude_status_body(false, "none")),
    );
    // Codex prints account text on a successful status too.
    let codex = stub(
        dir.path(),
        "codex",
        &format!("echo 'Logged in using ChatGPT as {CANARY_EMAIL} ({CANARY_ORG}) in {CANARY_DIR}'"),
    );
    let service = service(Some(claude), Some(codex), Duration::from_secs(5));
    let served = service
        .state_result(&ProviderLoginRequestV1::default(), true)
        .await;

    let json = serde_json::to_value(&served).unwrap();
    let rows = json["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        let mut row_keys: Vec<_> = row.as_object().unwrap().keys().cloned().collect();
        row_keys.sort();
        assert_eq!(row_keys, ["login", "provider", "remedy"]);
        let mut login_keys: Vec<_> = row["login"].as_object().unwrap().keys().cloned().collect();
        login_keys.sort();
        assert_eq!(login_keys, ["checked_at", "method", "state"]);
    }
    assert_eq!(rows[0]["login"]["state"], "logged_out");
    assert_eq!(rows[1]["login"]["state"], "logged_in");
    assert_eq!(rows[1]["login"]["method"], "chatgpt");

    // The satellite health report is the same three facts per provider.
    let health = serde_json::to_value(service.health_reports()).unwrap();
    for entry in health.as_array().unwrap() {
        let mut keys: Vec<_> = entry.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["checked_at", "method", "provider", "state"]);
    }

    let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        captured.contains("provider login probe finished"),
        "{captured}"
    );
    assert!(captured.contains("state=\"logged_out\""), "{captured}");
    for canary in [CANARY_EMAIL, CANARY_ORG, CANARY_DIR] {
        let payload = format!("{json}{health}{captured}");
        assert_eq!(payload.matches(canary).count(), 0, "{canary} leaked");
    }
}

struct CountingRunner {
    calls: std::sync::atomic::AtomicUsize,
    outcome: Mutex<ProbeRun>,
    delay: Duration,
}

impl CountingRunner {
    fn new(outcome: ProbeRun, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            outcome: Mutex::new(outcome),
            delay,
        })
    }
    fn set(&self, outcome: ProbeRun) {
        *self.outcome.lock().unwrap() = outcome;
    }
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl LoginProbeRunner for CountingRunner {
    async fn run(&self, _provider: LoginProvider) -> ProbeRun {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.outcome.lock().unwrap().clone()
    }
}

fn exited(code: i32, stdout: &str) -> ProbeRun {
    ProbeRun::Exited {
        code: Some(code),
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
    }
}

#[tokio::test]
async fn results_are_cached_and_one_probe_per_provider_is_in_flight() {
    let runner = CountingRunner::new(
        exited(0, "Logged in using ChatGPT"),
        Duration::from_millis(150),
    );
    let service = Arc::new(ProviderLoginService::new(
        runner.clone(),
        Duration::from_secs(60),
    ));

    // Ten concurrent callers share one probe.
    let callers = (0..10).map(|_| {
        let service = Arc::clone(&service);
        async move { service.ensure_fresh(LoginProvider::Codex).await }
    });
    let logins = futures::future::join_all(callers).await;
    assert!(
        logins
            .iter()
            .all(|login| login.state == ProviderLoginState::LoggedIn)
    );
    assert_eq!(runner.calls(), 1);
    assert_eq!(service.probes_started(), 1);

    // Inside the TTL a read does not probe; an operator refresh does.
    service.ensure_fresh(LoginProvider::Codex).await;
    assert_eq!(runner.calls(), 1);
    service.refresh(LoginProvider::Codex).await;
    assert_eq!(runner.calls(), 2);

    // Concurrent refreshes started together also share one probe.
    let before = runner.calls();
    let refreshes = (0..5).map(|_| {
        let service = Arc::clone(&service);
        async move { service.refresh(LoginProvider::Codex).await }
    });
    futures::future::join_all(refreshes).await;
    assert_eq!(runner.calls(), before + 1);
}

#[tokio::test]
async fn a_stale_result_is_probed_again_after_the_ttl() {
    let runner = CountingRunner::new(exited(0, "Logged in using ChatGPT"), Duration::ZERO);
    let service = ProviderLoginService::new(runner.clone(), Duration::from_millis(50));
    service.ensure_fresh(LoginProvider::Codex).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    service.ensure_fresh(LoginProvider::Codex).await;
    assert_eq!(runner.calls(), 2);
}

#[tokio::test]
async fn a_stale_logged_out_record_is_probed_before_a_launch_is_refused() {
    let runner = CountingRunner::new(exited(1, "Not logged in"), Duration::ZERO);
    let service = ProviderLoginService::new(runner.clone(), Duration::from_millis(50));
    service.refresh(LoginProvider::Codex).await;
    assert!(service.launch_refusal(LoginProvider::Codex).await.is_some());
    // The operator logs in; once the record is stale the next launch re-probes
    // and is admitted at once.
    runner.set(exited(0, "Logged in using ChatGPT"));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(service.launch_refusal(LoginProvider::Codex).await, None);
    assert_eq!(
        service.login(LoginProvider::Codex).state,
        ProviderLoginState::LoggedIn
    );
}

#[tokio::test]
async fn logged_in_to_logged_out_is_one_transition_until_the_login_returns() {
    let runner = CountingRunner::new(exited(0, "Logged in using ChatGPT"), Duration::ZERO);
    let service = ProviderLoginService::new(runner.clone(), Duration::from_secs(60));

    // Logged out from the first probe is not a transition (nothing was lost).
    runner.set(exited(1, "Not logged in"));
    service.refresh(LoginProvider::Codex).await;
    assert!(service.logout_transitions().is_empty());

    runner.set(exited(0, "Logged in using ChatGPT"));
    service.refresh(LoginProvider::Codex).await;
    assert!(service.logout_transitions().is_empty());

    // A timeout between two definite answers does not hide the transition.
    runner.set(ProbeRun::TimedOut);
    service.refresh(LoginProvider::Codex).await;
    runner.set(exited(1, "Not logged in"));
    service.refresh(LoginProvider::Codex).await;
    let first = service.logout_transitions();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0, "codex");

    // A second logged-out probe keeps the same transition (one notice).
    service.refresh(LoginProvider::Codex).await;
    assert_eq!(service.logout_transitions(), first);

    // Logging back in clears it; a later logout is a new transition.
    runner.set(exited(0, "Logged in using ChatGPT"));
    service.refresh(LoginProvider::Codex).await;
    assert!(service.logout_transitions().is_empty());
    runner.set(exited(1, "Not logged in"));
    service.refresh(LoginProvider::Codex).await;
    let second = service.logout_transitions();
    assert_eq!(second.len(), 1);
    assert!(second[0].1 >= first[0].1);
}

#[test]
fn only_a_cli_login_launch_needs_a_probed_login() {
    use rsi_common::types::SessionProvider;
    let claude = |model: Option<&str>| LoginProvider::for_launch(SessionProvider::Claude, model);
    assert_eq!(claude(None), Some(LoginProvider::Claude));
    assert_eq!(claude(Some("claude-sonnet-5")), Some(LoginProvider::Claude));
    // A Bedrock Claude model runs on the injected Bedrock credential.
    assert_eq!(claude(Some("us.anthropic.claude-sonnet-5-v1:0")), None);
    for provider in [SessionProvider::Codex, SessionProvider::CodexAppServer] {
        assert_eq!(
            LoginProvider::for_launch(provider, None),
            Some(LoginProvider::Codex)
        );
    }
    for provider in [
        SessionProvider::OpenRouter,
        SessionProvider::Pioneer,
        SessionProvider::Bedrock,
        SessionProvider::Local,
        SessionProvider::Harness,
    ] {
        assert_eq!(
            LoginProvider::for_launch(provider, None),
            None,
            "{provider:?}"
        );
    }
}

#[tokio::test]
async fn the_operator_method_refuses_a_session_token_and_an_unknown_provider() {
    let runner = CountingRunner::new(exited(1, "Not logged in"), Duration::ZERO);
    let service = ProviderLoginService::new(runner.clone(), Duration::from_secs(60));

    let refused = handle_operator_method(
        &service,
        rsi_common::provider_login::METHOD_GET,
        true,
        &serde_json::Value::Null,
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("not available to session-attributed callers"),
        "{refused}"
    );
    assert_eq!(runner.calls(), 0);

    let unknown = handle_operator_method(
        &service,
        rsi_common::provider_login::METHOD_GET,
        false,
        &serde_json::json!({"provider": "openrouter"}),
    )
    .await
    .unwrap_err();
    assert!(
        unknown
            .to_string()
            .contains("provider_login_unknown_provider"),
        "{unknown}"
    );

    let refreshed = handle_operator_method(
        &service,
        rsi_common::provider_login::METHOD_REFRESH,
        false,
        &serde_json::json!({"provider": "codex"}),
    )
    .await
    .unwrap();
    let result: ProviderLoginStateResultV1 = serde_json::from_value(refreshed).unwrap();
    assert_eq!(result.providers.len(), 1);
    assert_eq!(result.providers[0].provider, "codex");
    assert_eq!(
        result.providers[0].login.state,
        ProviderLoginState::LoggedOut
    );
    assert!(result.providers[0].remedy.contains("`codex login`"));
    assert_eq!(runner.calls(), 1);
}

/// #2810: the status command is built with the launch scrub, so every provider
/// credential variable a launch removes is removed from the probe too, while
/// nothing the launch keeps (the login and config directories) is touched.
#[test]
fn the_probe_command_removes_every_credential_variable_a_launch_removes() {
    for provider in LoginProvider::ALL {
        let command = probe_command(std::path::Path::new("/bin/true"), provider);
        let removed: Vec<String> = command
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for name in crate::vault::slots::scrubbed_env_var_names() {
            assert!(
                removed.iter().any(|removed| removed == name),
                "{} probe keeps {name}",
                provider.name()
            );
        }
        for name in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"] {
            assert!(removed.iter().any(|removed| removed == name), "{name}");
        }
        for kept in ["HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "PATH"] {
            assert!(
                command
                    .as_std()
                    .get_envs()
                    .all(|(name, _)| name.to_string_lossy() != kept),
                "{kept} must stay inherited"
            );
        }
    }
}

/// Hub #7015: the operator-login refresh command is pinned: its argv (the
/// local `/cost` command, no settings, MCP servers or transcript), every
/// token, endpoint and provider-route variable removed (the two the launch
/// scrub misses, `CLAUDE_CODE_OAUTH_TOKEN` and `ANTHROPIC_AUTH_TOKEN`, by
/// name; any inherited `ANTHROPIC_*` or `CLAUDE_CODE_USE_*` by prefix), and
/// the model API pointed at the dead loopback endpoint. `HOME`,
/// `CLAUDE_CONFIG_DIR` and `PATH` stay inherited: it is the operator's own
/// login.
#[test]
fn the_login_refresh_command_runs_cost_with_no_token_or_route_variable() {
    let inherited = [
        "PATH",
        "HOME",
        "CLAUDE_CONFIG_DIR",
        "ANTHROPIC_BEDROCK_BASE_URL",
        "ANTHROPIC_CUSTOM_HEADERS",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_OAUTH_SOMETHING_NEW",
    ]
    .map(std::ffi::OsString::from);
    let cwd = std::path::Path::new("/nonexistent/refresh-cwd");
    let command = login_refresh_command_from(std::path::Path::new("/bin/true"), cwd, inherited);
    let command = command.as_std();
    assert_eq!(
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        [
            "-p",
            "/cost",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--no-session-persistence"
        ]
    );
    assert_eq!(command.get_current_dir(), Some(cwd));
    let mut removed = std::collections::BTreeSet::new();
    let mut set = std::collections::BTreeMap::new();
    for (name, value) in command.get_envs() {
        let name = name.to_string_lossy().into_owned();
        match value {
            Some(value) => {
                set.insert(name, value.to_string_lossy().into_owned());
            }
            None => {
                removed.insert(name);
            }
        }
    }
    assert_eq!(
        set,
        std::collections::BTreeMap::from([
            (
                "ANTHROPIC_BASE_URL".to_string(),
                "https://127.0.0.1:0".to_string()
            ),
            (
                rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE.to_string(),
                rsi_common::identity::process_ownership_namespace()
            ),
        ])
    );
    let mut expected: std::collections::BTreeSet<String> =
        crate::vault::slots::scrubbed_env_var_names()
            .map(str::to_string)
            .collect();
    expected.extend(
        [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_OAUTH_CLIENT_ID",
            "CLAUDE_CODE_OAUTH_SCOPES",
            "CLAUDE_CODE_CUSTOM_OAUTH_URL",
            "CLAUDE_LOCAL_OAUTH_API_BASE",
            "CLAUDE_LOCAL_OAUTH_APPS_BASE",
            "CLAUDE_LOCAL_OAUTH_CONSOLE_BASE",
            "ANTHROPIC_UNIX_SOCKET",
            "ANTHROPIC_BEDROCK_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_OAUTH_SOMETHING_NEW",
        ]
        .map(str::to_string),
    );
    // The endpoint is set, not removed: it is in `set` above.
    expected.remove("ANTHROPIC_BASE_URL");
    // #9516/#9517: the provider-child chokepoint also removes every variable of the old harness
    // this process inherited (a test job runs inside an old harness session), so that a library
    // user that never passed `identity::enter_process` cannot hand one to a login child.
    expected.extend(
        rsi_common::identity::old_harness::inherited_env_names()
            .iter()
            .map(|name| name.to_string_lossy().into_owned()),
    );
    assert_eq!(removed, expected);
}

/// Environment the re-executed refresh fixture below reads.
const ENV_REFRESH_FIXTURE_DIR: &str = "SEED_LOGIN_REFRESH_ENV_FIXTURE_DIR";

/// Child half of the test below: runs the refresh command against the stub
/// `claude` in a process whose own environment inherited token, endpoint and
/// route variables (the daemon's situation). A plain `--ignored` run without
/// the fixture directory does nothing.
#[tokio::test]
#[ignore = "re-executed by inherited_tokens_and_routes_never_reach_the_login_refresh_run"]
async fn inherited_env_refresh_fixture() {
    let Some(dir) = std::env::var_os(ENV_REFRESH_FIXTURE_DIR).map(PathBuf::from) else {
        return;
    };
    assert!(std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_some());
    let run = run_contained(
        login_refresh_command(&dir.join("claude"), &dir),
        Duration::from_secs(10),
    )
    .await;
    let code = match run {
        ProbeRun::Exited { code, .. } => code,
        other => panic!("{other:?}"),
    };
    std::fs::write(dir.join("verdict"), format!("{code:?}")).unwrap();
}

/// Hub #7015 end to end: a daemon that inherited
/// `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_AUTH_TOKEN`, an `ANTHROPIC_BASE_URL`,
/// a Bedrock route and a custom OAuth endpoint starts the (stub) `claude`
/// with none of them: the stub sees only the dead model endpoint, the pinned
/// argv, its private working directory and the operator's own `HOME` and
/// `CLAUDE_CONFIG_DIR`. The stub records presence only, never a value this
/// test did not choose.
#[test]
fn inherited_tokens_and_routes_never_reach_the_login_refresh_run() {
    let dir = tempfile::tempdir().unwrap();
    let dir_path = std::fs::canonicalize(dir.path()).unwrap();
    let home = dir_path.join("home");
    let claude_config = dir_path.join("claude-config");
    for path in [&home, &claude_config] {
        std::fs::create_dir(path).unwrap();
    }
    let report = dir_path.join("refresh-report");
    stub(
        &dir_path,
        "claude",
        &format!(
            "report='{report}'\n\
             for name in CLAUDE_CODE_OAUTH_TOKEN ANTHROPIC_AUTH_TOKEN ANTHROPIC_API_KEY \
             CLAUDE_CODE_USE_BEDROCK CLAUDE_CODE_CUSTOM_OAUTH_URL ANTHROPIC_UNIX_SOCKET; do\n\
             eval \"value=\\${{$name+set}}\"\n\
             echo \"$name=${{value:-unset}}\" >> \"$report\"\n\
             done\n\
             echo \"base_url=$ANTHROPIC_BASE_URL\" >> \"$report\"\n\
             echo \"argv=$*\" >> \"$report\"\n\
             [ \"$(pwd -P)\" = '{cwd}' ] && echo cwd=private >> \"$report\"\n\
             [ \"$CLAUDE_CONFIG_DIR\" = '{claude_config}' ] && echo claude_config=inherited >> \"$report\"\n\
             [ \"$HOME\" = '{home}' ] && echo home=inherited >> \"$report\"\n\
             exit 0",
            report = report.display(),
            cwd = dir_path.display(),
            claude_config = claude_config.display(),
            home = home.display(),
        ),
    );
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "provider_login::tests::inherited_env_refresh_fixture",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &claude_config)
        .env(ENV_REFRESH_FIXTURE_DIR, &dir_path)
        .env("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat-synthetic")
        .env("ANTHROPIC_AUTH_TOKEN", "synthetic-auth-token")
        .env("ANTHROPIC_API_KEY", "sk-test-synthetic-anthropic")
        .env("ANTHROPIC_BASE_URL", "https://proxy.invalid")
        .env("CLAUDE_CODE_USE_BEDROCK", "1")
        .env("CLAUDE_CODE_CUSTOM_OAUTH_URL", "https://oauth.invalid")
        .env("ANTHROPIC_UNIX_SOCKET", "/nonexistent/socket")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "fixture failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dir_path.join("verdict")).unwrap(),
        "Some(0)"
    );
    assert_eq!(
        std::fs::read_to_string(&report)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "CLAUDE_CODE_OAUTH_TOKEN=unset",
            "ANTHROPIC_AUTH_TOKEN=unset",
            "ANTHROPIC_API_KEY=unset",
            "CLAUDE_CODE_USE_BEDROCK=unset",
            "CLAUDE_CODE_CUSTOM_OAUTH_URL=unset",
            "ANTHROPIC_UNIX_SOCKET=unset",
            "base_url=https://127.0.0.1:0",
            "argv=-p /cost --strict-mcp-config --setting-sources  --no-session-persistence",
            "cwd=private",
            "claude_config=inherited",
            "home=inherited",
        ]
    );
}

/// Environment the re-executed fixture below reads; set only on that child.
const ENV_FIXTURE_DIR: &str = "SEED_LOGIN_PROBE_ENV_FIXTURE_DIR";
const ENV_FIXTURE_CONTROL: &str = "SEED_LOGIN_PROBE_ENV_FIXTURE_CONTROL";

/// Child half of the test below: runs in a re-executed test process whose own
/// environment inherited synthetic provider keys (the daemon's situation),
/// probes the stub `claude` and writes the verdict. A plain `--ignored` run
/// without the fixture directory does nothing.
#[tokio::test]
#[ignore = "re-executed by an_inherited_api_key_never_reaches_the_probe_or_reads_as_logged_in"]
async fn inherited_env_probe_fixture() {
    let Some(dir) = std::env::var_os(ENV_FIXTURE_DIR).map(PathBuf::from) else {
        return;
    };
    assert!(
        std::env::var_os("ANTHROPIC_API_KEY").is_some(),
        "the fixture process itself holds the inherited key"
    );
    let runner = CliLoginRunner::with_binaries(
        HashMap::from([(LoginProvider::Claude, dir.join("claude"))]),
        Duration::from_secs(10),
    );
    let run = runner.run(LoginProvider::Claude).await;
    let (state, _) = interpret(LoginProvider::Claude, &run);
    std::fs::write(dir.join("verdict"), state.as_str()).unwrap();
}

/// #2810: a daemon that inherited `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` while
/// the CLI holds no login must not read `logged_in`: a launch scrubs those keys
/// and would fail logged out, so the probe sees exactly that environment.
///
/// #2826: the fixture never sees the caller's environment. It is re-executed
/// with `env_clear()` and only `PATH`, synthetic login/config directories, the
/// synthetic keys and the fixture's control values, and the stub records only
/// whether each variable under test is present (never a value it was not
/// given by this test). A synthetic canary stands in for an unrelated secret
/// the daemon holds: it reaches the probe like any ordinary variable, and
/// nothing the stub writes may contain it.
#[test]
fn an_inherited_api_key_never_reaches_the_probe_or_reads_as_logged_in() {
    const CANARY_NAME: &str = "SEED_TEST_SECRET_CANARY";
    const CANARY_VALUE: &str = "canary-6d1f0c";
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let claude_config = dir.path().join("claude-config");
    let codex_home = dir.path().join("codex-home");
    for path in [&home, &claude_config, &codex_home] {
        std::fs::create_dir(path).unwrap();
    }
    let report = dir.path().join("probe-report");
    // An api-key-only CLI: logged in exactly when the key reaches it. It
    // reports presence only, plus whether the control and config values are
    // the synthetic ones this test set.
    stub(
        dir.path(),
        "claude",
        &format!(
            "report='{report}'\n\
             for name in ANTHROPIC_API_KEY OPENAI_API_KEY {CANARY_NAME}; do\n\
             eval \"value=\\${{$name+set}}\"\n\
             echo \"$name=${{value:-unset}}\" >> \"$report\"\n\
             done\n\
             [ \"${ENV_FIXTURE_CONTROL}\" = inherited ] && echo control=inherited >> \"$report\"\n\
             [ \"$CLAUDE_CONFIG_DIR\" = '{claude_config}' ] && echo claude_config=inherited >> \"$report\"\n\
             [ \"$HOME\" = '{home}' ] && echo home=inherited >> \"$report\"\n\
             if [ -n \"$ANTHROPIC_API_KEY\" ]; then\n\
             echo '{{\"loggedIn\":true,\"authMethod\":\"api_key\"}}'\n\
             else\n\
             echo '{{\"loggedIn\":false,\"authMethod\":\"none\"}}'\n\
             exit 1\n\
             fi",
            report = report.display(),
            claude_config = claude_config.display(),
            home = home.display(),
        ),
    );
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "provider_login::tests::inherited_env_probe_fixture",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("HOME", &home)
        .env("CLAUDE_CONFIG_DIR", &claude_config)
        .env("CODEX_HOME", &codex_home)
        .env(ENV_FIXTURE_DIR, dir.path())
        .env(ENV_FIXTURE_CONTROL, "inherited")
        .env(CANARY_NAME, CANARY_VALUE)
        .env("ANTHROPIC_API_KEY", "sk-test-synthetic-anthropic")
        .env("OPENAI_API_KEY", "sk-test-synthetic-openai")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "fixture failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("verdict")).unwrap(),
        ProviderLoginState::LoggedOut.as_str(),
        "an api-key-only environment reads as the scrubbed launch sees it"
    );
    let report = std::fs::read_to_string(&report).unwrap();
    let canary_present = format!("{CANARY_NAME}=set");
    assert_eq!(
        report.lines().collect::<Vec<_>>(),
        [
            "ANTHROPIC_API_KEY=unset",
            "OPENAI_API_KEY=unset",
            canary_present.as_str(),
            "control=inherited",
            "claude_config=inherited",
            "home=inherited",
        ],
        "the keys are scrubbed; the daemon's ordinary environment and login \
         directories reach the probe"
    );
    // Nothing the stub or the fixture wrote or printed holds the canary's value.
    for printed in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(printed).contains(CANARY_VALUE));
    }
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !String::from_utf8_lossy(&bytes).contains(CANARY_VALUE),
                "{} holds the canary's value",
                path.display()
            );
        }
    }
}

/// Whether `pid` no longer runs (gone, or a zombie waiting for its reaper).
fn process_gone(pid: i32) -> bool {
    if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
        == Err(nix::errno::Errno::ESRCH)
    {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        // `/proc/<pid>/stat` is `pid (comm) state ...`; `Z` is a zombie.
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start())
        {
            return rest.starts_with('Z') || rest.starts_with('X');
        }
    }
    false
}

/// The pid a stub recorded, then whether it is gone within a few seconds.
async fn descendant_is_reaped(pid_file: &std::path::Path) -> bool {
    let pid: i32 = std::fs::read_to_string(pid_file)
        .expect("the stub recorded its descendant")
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if process_gone(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // Do not leave it behind for the rest of the run.
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    false
}

/// #2812: a status command that forks a descendant and hangs is stopped as a
/// whole tree at the probe deadline, not only its immediate process.
#[tokio::test]
async fn a_timed_out_probe_leaves_no_descendant_running() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("descendant.pid");
    let codex = stub(
        dir.path(),
        "codex",
        &format!("sleep 300 &\necho $! > '{}'\nwait", pid_file.display()),
    );
    let service = service(None, Some(codex), Duration::from_secs(2));
    let started = Instant::now();
    let login = service.refresh(LoginProvider::Codex).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(login.state, ProviderLoginState::Unknown);
    assert!(
        descendant_is_reaped(&pid_file).await,
        "the forked descendant survived the probe deadline"
    );
}

/// #2812: a caller that stops waiting (the status read's own deadline, a
/// cancelled task) drops the probe; the dropped probe stops its whole tree.
#[tokio::test]
async fn a_cancelled_probe_leaves_no_descendant_running() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("descendant.pid");
    let codex = stub(
        dir.path(),
        "codex",
        &format!("sleep 300 &\necho $! > '{}'\nwait", pid_file.display()),
    );
    let runner = CliLoginRunner::with_binaries(
        HashMap::from([(LoginProvider::Codex, codex)]),
        Duration::from_secs(60),
    );
    let probe = runner.run(LoginProvider::Codex);
    let pid_written = async {
        while !pid_file.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The pid is written by `echo`; give it a moment to be complete.
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    tokio::select! {
        _ = probe => panic!("the hanging probe finished on its own"),
        () = pid_written => {}
    }
    assert!(
        descendant_is_reaped(&pid_file).await,
        "the forked descendant survived the cancelled probe"
    );
}

/// #2812: a status command that exits while a helper it forked keeps running
/// (holding the output pipe, or detached from it) is answered normally, and
/// the helper is stopped with it. Linux and macOS: the leader is observed
/// unreaped, so its group can still be signalled after it exits.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[tokio::test]
async fn a_probe_that_exits_stops_the_helpers_it_left_running() {
    for (name, background) in [
        ("holds-pipe", "sleep 300 &"),
        ("detached", "sleep 300 </dev/null >/dev/null 2>&1 &"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant.pid");
        let codex = stub(
            dir.path(),
            "codex",
            &format!(
                "{background}\necho $! > '{}'\necho 'Logged in using ChatGPT'",
                pid_file.display()
            ),
        );
        let service = service(None, Some(codex), Duration::from_secs(10));
        let started = Instant::now();
        let login = service.refresh(LoginProvider::Codex).await;
        assert!(started.elapsed() < Duration::from_secs(5), "{name}");
        assert_eq!(login.state, ProviderLoginState::LoggedIn, "{name}");
        assert!(descendant_is_reaped(&pid_file).await, "{name} survived");
    }
}

/// #130: an offline daemon starts no status command (`claude auth status`
/// reaches the provider's API); each login reads `unknown` and never refuses.
#[tokio::test]
async fn an_offline_login_probe_starts_no_cli_and_reads_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("started");
    let body = format!("echo \"$0 $@\" >> '{}'\nexit 1", marker.display());
    let mut binaries = HashMap::new();
    binaries.insert(LoginProvider::Claude, stub(dir.path(), "claude", &body));
    binaries.insert(LoginProvider::Codex, stub(dir.path(), "codex", &body));
    let runner = CliLoginRunner::with_binaries(binaries, Duration::from_secs(5)).with_offline(true);
    let service = ProviderLoginService::new(Arc::new(runner), Duration::from_secs(60));
    for provider in LoginProvider::ALL {
        let login = service.refresh(provider).await;
        assert_eq!(login.state, ProviderLoginState::Unknown);
        assert_eq!(service.launch_refusal(provider).await, None);
    }
    assert!(!marker.exists(), "an offline probe started a CLI");
}

#[tokio::test]
async fn claude_probe_switch_clears_hold_but_same_or_unknown_account_preserves_it() {
    struct Runner(Mutex<std::collections::VecDeque<ProbeRun>>);
    #[async_trait::async_trait]
    impl LoginProbeRunner for Runner {
        async fn run(&self, _: LoginProvider) -> ProbeRun {
            self.0.lock().unwrap().pop_front().unwrap()
        }
    }
    let reply = |identity: Option<&str>| ProbeRun::Exited {
        code: Some(0),
        stdout: serde_json::to_vec(&serde_json::json!({
            "loggedIn": true, "authMethod": "claude.ai", "email": identity,
        }))
        .unwrap(),
        stderr: Vec::new(),
    };
    let runner = Arc::new(Runner(Mutex::new(std::collections::VecDeque::from([
        reply(Some("account-a@example.test")),
        reply(Some("account-a@example.test")),
        ProbeRun::TimedOut,
        reply(None),
        reply(Some("account-b@example.test")),
    ]))));
    let store = Arc::new(rsid_core::store_lock::Mutex::new(
        crate::store::Store::open_in_memory().unwrap(),
    ));
    let service = ProviderLoginService::new(runner, Duration::ZERO);
    service.attach_rate_limit_store(&store);
    service.set_billing_store(&store);
    service.refresh(LoginProvider::Claude).await;
    {
        let store = store.lock().await;
        store
            .upsert_provider_rate_limit_snapshot(
                &rsi_common::rpc::ProviderRateLimitSnapshot {
                    provider: rsi_common::types::SessionProvider::Claude,
                    status: None,
                    rate_limit_type: None,
                    overage_status: None,
                    is_using_overage: false,
                    observed_at: Utc::now(),
                    stale_reason: None,
                    windows: vec![rsi_common::rpc::ProviderRateLimitWindow {
                        window_key: "seven_day".into(),
                        utilization: 1.0,
                        resets_at_epoch: Some((Utc::now() + chrono::Duration::days(4)).timestamp()),
                    }],
                },
                None,
            )
            .unwrap();
    }
    for _ in 0..3 {
        service.refresh(LoginProvider::Claude).await;
        assert!(
            store
                .lock()
                .await
                .provider_usage_window_hold_until(
                    rsi_common::types::SessionProvider::Claude,
                    Utc::now(),
                )
                .unwrap()
                .is_some()
        );
    }
    service.refresh(LoginProvider::Claude).await;
    assert_eq!(
        store
            .lock()
            .await
            .provider_usage_window_hold_until(
                rsi_common::types::SessionProvider::Claude,
                Utc::now(),
            )
            .unwrap(),
        None
    );
    let fingerprint = store
        .lock()
        .await
        .get_daemon_setting("provider_rate_limits.account.Claude")
        .unwrap()
        .unwrap();
    assert_eq!(fingerprint.len(), 64, "only an opaque digest is retained");
    assert_eq!(
        store
            .lock()
            .await
            .get_daemon_setting("billing_login.claude")
            .unwrap()
            .as_deref(),
        Some("claude.ai")
    );
}

const CODEX_TEST_TOKEN: &str = "sk-live-token-canary-672";

fn codex_auth_json(account_id: Option<&str>) -> String {
    serde_json::json!({
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": CODEX_TEST_TOKEN,
            "access_token": CODEX_TEST_TOKEN,
            "refresh_token": CODEX_TEST_TOKEN,
            "account_id": account_id,
        },
    })
    .to_string()
}

#[test]
fn codex_auth_fingerprint_is_stable_per_account_and_carries_no_secret() {
    let a = codex_auth_fingerprint(codex_auth_json(Some("acct-aaaa")).as_bytes()).unwrap();
    let again = codex_auth_fingerprint(codex_auth_json(Some("acct-aaaa")).as_bytes()).unwrap();
    let b = codex_auth_fingerprint(codex_auth_json(Some("acct-bbbb")).as_bytes()).unwrap();
    assert_eq!(a, again);
    assert_ne!(a, b);
    assert_eq!(a.len(), 64);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    for secret in ["acct-aaaa", CODEX_TEST_TOKEN] {
        assert!(!a.contains(secret), "the digest must not carry {secret}");
    }
    // The e-mail fingerprint of the plan-window poll is a different namespace.
    assert_ne!(
        Some(a),
        account_fingerprint(&serde_json::json!({"accountId": "acct-aaaa"}))
    );
}

#[test]
fn codex_auth_without_an_account_id_has_no_fingerprint() {
    assert_eq!(
        codex_auth_fingerprint(codex_auth_json(None).as_bytes()),
        None
    );
    assert_eq!(
        codex_auth_fingerprint(codex_auth_json(Some("")).as_bytes()),
        None
    );
    assert_eq!(
        codex_auth_fingerprint(br#"{"OPENAI_API_KEY":"sk-x","tokens":null}"#),
        None
    );
    assert_eq!(codex_auth_fingerprint(b"not json"), None);
}

#[tokio::test]
async fn codex_probe_account_switch_clears_the_hold_but_the_same_account_keeps_it() {
    use rsi_common::types::SessionProvider::Codex;
    let home = tempfile::tempdir().unwrap();
    let auth = home.path().join("auth.json");
    std::fs::write(&auth, codex_auth_json(Some("acct-aaaa"))).unwrap();
    let service = ProviderLoginService::new(
        CountingRunner::new(exited(0, "Logged in using ChatGPT"), Duration::ZERO),
        Duration::ZERO,
    );
    service.set_codex_home(home.path().to_path_buf());
    let store = Arc::new(rsid_core::store_lock::Mutex::new(
        crate::store::Store::open_in_memory().unwrap(),
    ));
    service.attach_rate_limit_store(&store);
    service.refresh(LoginProvider::Codex).await;
    store
        .lock()
        .await
        .upsert_provider_rate_limit_snapshot(
            &rsi_common::rpc::ProviderRateLimitSnapshot {
                provider: Codex,
                status: None,
                rate_limit_type: None,
                overage_status: None,
                is_using_overage: false,
                observed_at: Utc::now(),
                stale_reason: None,
                windows: vec![rsi_common::rpc::ProviderRateLimitWindow {
                    window_key: "secondary".into(),
                    utilization: 1.0,
                    resets_at_epoch: Some((Utc::now() + chrono::Duration::days(4)).timestamp()),
                }],
            },
            None,
        )
        .unwrap();
    let held = || async {
        store
            .lock()
            .await
            .provider_usage_window_hold_until(Codex, Utc::now())
            .unwrap()
            .is_some()
    };
    assert!(held().await);
    // The same account on a later probe, and a plan-window poll that names the
    // same account by its e-mail, leave the hold alone.
    service.refresh(LoginProvider::Codex).await;
    store
        .lock()
        .await
        .observe_provider_rate_limit_account(Codex, None, "poll-fingerprint", Utc::now())
        .unwrap();
    service.refresh(LoginProvider::Codex).await;
    assert!(
        held().await,
        "same account and a second source keep the hold"
    );
    // A missing or unreadable auth file is no identity and never clears it.
    std::fs::write(&auth, "not json").unwrap();
    service.refresh(LoginProvider::Codex).await;
    assert!(held().await);
    // Re-login to another account: the probe alone invalidates the old window.
    std::fs::write(&auth, codex_auth_json(Some("acct-bbbb"))).unwrap();
    service.refresh(LoginProvider::Codex).await;
    assert!(!held().await);
    let store = store.lock().await;
    let stored = store
        .get_daemon_setting("provider_rate_limits.account.Codex.auth")
        .unwrap()
        .unwrap();
    assert_eq!(stored.len(), 64, "only an opaque digest is retained");
    for key in [
        "provider_rate_limits.account.Codex.auth",
        "provider_rate_limits.account.Codex",
        "provider_rate_limits.invalidated_at.Codex",
    ] {
        let value = store.get_daemon_setting(key).unwrap().unwrap_or_default();
        for secret in ["acct-aaaa", "acct-bbbb", CODEX_TEST_TOKEN] {
            assert!(!value.contains(secret), "{key} stores {secret}");
        }
    }
}

#[tokio::test]
async fn a_logged_out_codex_probe_reads_no_auth_file() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("auth.json"),
        codex_auth_json(Some("acct-aaaa")),
    )
    .unwrap();
    let service = ProviderLoginService::new(
        CountingRunner::new(exited(1, "Not logged in"), Duration::ZERO),
        Duration::ZERO,
    );
    service.set_codex_home(home.path().to_path_buf());
    let store = Arc::new(rsid_core::store_lock::Mutex::new(
        crate::store::Store::open_in_memory().unwrap(),
    ));
    service.attach_rate_limit_store(&store);
    service.refresh(LoginProvider::Codex).await;
    assert_eq!(
        store
            .lock()
            .await
            .get_daemon_setting("provider_rate_limits.account.Codex.auth")
            .unwrap(),
        None
    );
}

fn codex_probe_fixture(
    account: &str,
) -> (
    tempfile::TempDir,
    ProviderLoginService,
    Arc<rsid_core::store_lock::Mutex<crate::store::Store>>,
) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("auth.json"),
        codex_auth_json(Some(account)),
    )
    .unwrap();
    let service = ProviderLoginService::new(
        CountingRunner::new(exited(0, "Logged in using ChatGPT"), Duration::ZERO),
        Duration::ZERO,
    );
    service.set_codex_home(home.path().to_path_buf());
    let store = Arc::new(rsid_core::store_lock::Mutex::new(
        crate::store::Store::open_in_memory().unwrap(),
    ));
    service.attach_rate_limit_store(&store);
    (home, service, store)
}

fn exhausted_codex_window() -> rsi_common::rpc::ProviderRateLimitSnapshot {
    rsi_common::rpc::ProviderRateLimitSnapshot {
        provider: rsi_common::types::SessionProvider::Codex,
        status: None,
        rate_limit_type: None,
        overage_status: None,
        is_using_overage: false,
        observed_at: Utc::now(),
        stale_reason: None,
        windows: vec![rsi_common::rpc::ProviderRateLimitWindow {
            window_key: "secondary".into(),
            utilization: 1.0,
            resets_at_epoch: Some((Utc::now() + chrono::Duration::days(4)).timestamp()),
        }],
    }
}

/// The login-probe fingerprint of the test `auth.json` for `account`, as the
/// plan-window poll pairs it with the e-mail fingerprint it handles.
fn probe_fingerprint_of(account: &str) -> String {
    codex_auth_fingerprint(codex_auth_json(Some(account)).as_bytes()).unwrap()
}

/// #687 and hub #4212: the poll detects the switch, pairs it with the probe's
/// fingerprint of the new account and stores the new account's exhausted window;
/// the probe then sees the same switch against its stale baseline and must not
/// invalidate that window a second time.
#[tokio::test]
async fn a_poll_detected_switch_then_a_probe_detection_keeps_the_new_account_hold() {
    use rsi_common::types::SessionProvider::Codex;
    let (home, service, store) = codex_probe_fixture("acct-aaaa");
    let auth = home.path().join("auth.json");
    let held = || async {
        store
            .lock()
            .await
            .provider_usage_window_hold_until(Codex, Utc::now())
            .unwrap()
            .is_some()
    };
    // Both sources know account A.
    service.refresh(LoginProvider::Codex).await;
    store
        .lock()
        .await
        .observe_provider_rate_limit_account(Codex, None, "poll-a", Utc::now())
        .unwrap();
    // The operator switches to B. The poll sees it first and stores B's windows.
    std::fs::write(&auth, codex_auth_json(Some("acct-bbbb"))).unwrap();
    {
        let store = store.lock().await;
        let paired = probe_fingerprint_of("acct-bbbb");
        assert!(
            store
                .observe_provider_rate_limit_account_paired(
                    Codex,
                    None,
                    None,
                    "poll-b",
                    &[(Some(crate::store::CODEX_AUTH_ACCOUNT_SOURCE), &paired)],
                    Utc::now(),
                )
                .unwrap()
        );
        store
            .upsert_provider_rate_limit_snapshot(&exhausted_codex_window(), None)
            .unwrap();
    }
    assert!(held().await, "the poll's fresh window holds account B");
    // The probe now detects the same switch against its stale baseline.
    service.refresh(LoginProvider::Codex).await;
    assert!(held().await, "the same switch is not invalidated twice");
    // The probe's baseline moved to B: a later real switch still invalidates.
    std::fs::write(&auth, codex_auth_json(Some("acct-cccc"))).unwrap();
    service.refresh(LoginProvider::Codex).await;
    assert!(!held().await, "a genuine second switch still invalidates");
    let store = store.lock().await;
    for key in [
        "provider_rate_limits.account.Codex.auth",
        "provider_rate_limits.switch_handled.Codex",
    ] {
        let value = store.get_daemon_setting(key).unwrap().unwrap_or_default();
        for secret in ["acct-aaaa", "acct-bbbb", "acct-cccc", CODEX_TEST_TOKEN] {
            assert!(!value.contains(secret), "{key} stores {secret}");
        }
    }
}

/// hub #4212: the poll handles B, the operator moves to C before the probe
/// looks. The probe's new fingerprint is C's, not the one paired with B, so it
/// invalidates and B's stale exhausted window no longer holds C.
#[tokio::test]
async fn a_poll_detected_switch_then_a_probe_that_sees_a_third_account_invalidates() {
    use rsi_common::types::SessionProvider::Codex;
    let (home, service, store) = codex_probe_fixture("acct-aaaa");
    service.refresh(LoginProvider::Codex).await;
    {
        let store = store.lock().await;
        store
            .observe_provider_rate_limit_account(Codex, None, "poll-a", Utc::now())
            .unwrap();
        let paired = probe_fingerprint_of("acct-bbbb");
        store
            .observe_provider_rate_limit_account_paired(
                Codex,
                None,
                None,
                "poll-b",
                &[(Some(crate::store::CODEX_AUTH_ACCOUNT_SOURCE), &paired)],
                Utc::now(),
            )
            .unwrap();
        store
            .upsert_provider_rate_limit_snapshot(&exhausted_codex_window(), None)
            .unwrap();
        assert!(
            store
                .provider_usage_window_hold_until(Codex, Utc::now())
                .unwrap()
                .is_some()
        );
    }
    std::fs::write(
        home.path().join("auth.json"),
        codex_auth_json(Some("acct-cccc")),
    )
    .unwrap();
    service.refresh(LoginProvider::Codex).await;
    assert!(
        store
            .lock()
            .await
            .provider_usage_window_hold_until(Codex, Utc::now())
            .unwrap()
            .is_none(),
        "B's hold must not outlive the switch to C"
    );
}

/// The mirror order: the probe handles the switch first; the poll that sees it
/// afterwards invalidates and then stores the new account's windows, as it
/// always did, so the fresh hold stays.
#[tokio::test]
async fn a_probe_detected_switch_then_a_poll_detection_keeps_the_new_account_hold() {
    use rsi_common::types::SessionProvider::Codex;
    let (home, service, store) = codex_probe_fixture("acct-aaaa");
    service.refresh(LoginProvider::Codex).await;
    store
        .lock()
        .await
        .observe_provider_rate_limit_account(Codex, None, "poll-a", Utc::now())
        .unwrap();
    std::fs::write(
        home.path().join("auth.json"),
        codex_auth_json(Some("acct-bbbb")),
    )
    .unwrap();
    service.refresh(LoginProvider::Codex).await;
    let store = store.lock().await;
    store
        .observe_provider_rate_limit_account(Codex, None, "poll-b", Utc::now())
        .unwrap();
    store
        .upsert_provider_rate_limit_snapshot(&exhausted_codex_window(), None)
        .unwrap();
    assert!(
        store
            .provider_usage_window_hold_until(Codex, Utc::now())
            .unwrap()
            .is_some()
    );
}

/// hub #4211: the descriptor that is read is the one that is validated, and a
/// FIFO neither blocks the open nor yields bytes.
#[cfg(unix)]
#[test]
fn a_fifo_auth_path_is_rejected_without_blocking_and_a_swap_cannot_change_a_held_handle() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    nix::unistd::mkfifo(
        &fifo,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    // No writer exists: a blocking open would hang here forever.
    assert!(open_regular_file_nonblocking(&fifo).is_none());
    assert!(codex_auth_file_fingerprint(&fifo).is_none());

    // A path swapped to a FIFO after the open leaves the opened regular file
    // readable and intact: the bytes come from the validated descriptor.
    let auth = dir.path().join("auth.json");
    std::fs::write(&auth, codex_auth_json(Some("acct-aaaa"))).unwrap();
    let opened = open_regular_file_nonblocking(&auth).expect("regular file opens");
    std::fs::remove_file(&auth).unwrap();
    std::os::unix::fs::symlink(&fifo, &auth).unwrap();
    assert!(
        open_regular_file_nonblocking(&auth).is_none(),
        "the swapped path is a FIFO"
    );
    assert_eq!(
        codex_auth_fingerprint(&read_auth_bounded(opened).unwrap()),
        Some(probe_fingerprint_of("acct-aaaa")),
    );

    // The symlink policy is to follow: a link to a regular file reads its target,
    // and re-pointing it at another regular file reads that one.
    let (first, second) = (dir.path().join("a.json"), dir.path().join("b.json"));
    std::fs::write(&first, codex_auth_json(Some("acct-aaaa"))).unwrap();
    std::fs::write(&second, codex_auth_json(Some("acct-bbbb"))).unwrap();
    let link = dir.path().join("link.json");
    std::os::unix::fs::symlink(&first, &link).unwrap();
    assert_eq!(
        codex_auth_file_fingerprint(&link),
        Some(probe_fingerprint_of("acct-aaaa"))
    );
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&second, &link).unwrap();
    assert_eq!(
        codex_auth_file_fingerprint(&link),
        Some(probe_fingerprint_of("acct-bbbb"))
    );
}

#[tokio::test]
async fn a_missing_oversized_or_non_regular_codex_auth_file_has_no_identity() {
    let (home, service, store) = codex_probe_fixture("acct-aaaa");
    let auth = home.path().join("auth.json");
    let baseline = || async {
        store
            .lock()
            .await
            .get_daemon_setting("provider_rate_limits.account.Codex.auth")
            .unwrap()
    };
    // Missing file.
    std::fs::remove_file(&auth).unwrap();
    service.refresh(LoginProvider::Codex).await;
    assert_eq!(baseline().await, None);
    // Over 256 KiB: the read is cut short, so the JSON is incomplete.
    let padding = "x".repeat(300 * 1024);
    std::fs::write(
        &auth,
        format!(r#"{{"pad":"{padding}","tokens":{{"account_id":"acct-aaaa"}}}}"#),
    )
    .unwrap();
    service.refresh(LoginProvider::Codex).await;
    assert_eq!(baseline().await, None);
    // Not a regular file (a directory here; a FIFO would block an open).
    std::fs::remove_file(&auth).unwrap();
    std::fs::create_dir(&auth).unwrap();
    service.refresh(LoginProvider::Codex).await;
    assert_eq!(baseline().await, None);
}

#[tokio::test]
async fn a_codex_switch_publishes_the_invalidated_snapshot_once() {
    use rsi_common::types::SessionProvider::Codex;
    let (home, service, _store) = codex_probe_fixture("acct-aaaa");
    let bus = Arc::new(crate::bus::EventBus::new(16));
    *service.rate_limit_bus.lock().unwrap() = Some(Arc::downgrade(&bus));
    let mut events = bus.subscribe();
    service.refresh(LoginProvider::Codex).await;
    assert!(
        events.try_recv().is_err(),
        "the first observation is no switch"
    );
    std::fs::write(
        home.path().join("auth.json"),
        codex_auth_json(Some("acct-bbbb")),
    )
    .unwrap();
    service.refresh(LoginProvider::Codex).await;
    let event = events.try_recv().expect("a switch publishes");
    assert!(
        matches!(&*event, crate::bus::DaemonEvent::ProviderRateLimitUpdated { snapshot }
            if snapshot.provider == Codex && snapshot.windows.is_empty())
    );
    service.refresh(LoginProvider::Codex).await;
    assert!(
        events.try_recv().is_err(),
        "the same account publishes nothing"
    );
}

#[test]
fn an_empty_codex_home_is_unset() {
    use std::ffi::OsString;
    let user = Some(PathBuf::from("/home/u"));
    for env in [None, Some(OsString::new())] {
        assert_eq!(
            crate::codex_home::resolve_codex_home(env, user.clone()),
            Some(PathBuf::from("/home/u/.codex"))
        );
    }
    assert_eq!(
        crate::codex_home::resolve_codex_home(Some("/srv/codex".into()), user),
        Some(PathBuf::from("/srv/codex"))
    );
}

/// Hub #4263: a switch away and back leaves the same bytes under a new file
/// state, so the bracketing reads of one poll differ and prove no pairing.
#[cfg(unix)]
#[test]
fn a_login_rewritten_to_the_same_account_between_reads_proves_no_pairing() {
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auth.json");
    let install = |account: &str| {
        let staged = dir.path().join("staged");
        std::fs::write(&staged, codex_auth_json(Some(account))).unwrap();
        std::fs::rename(&staged, &auth).unwrap();
    };
    install("acct-bbbb");
    let before = codex_auth_generation_at(&auth).unwrap();
    let unchanged = codex_auth_generation_at(&auth);
    assert_eq!(
        before.clone().proven_fingerprint(unchanged.as_ref()),
        Some(probe_fingerprint_of("acct-bbbb"))
    );
    std::thread::sleep(Duration::from_millis(20));
    install("acct-cccc");
    std::thread::sleep(Duration::from_millis(20));
    install("acct-bbbb");
    let after = codex_auth_generation_at(&auth);
    assert!(after.is_some());
    assert_eq!(before.clone().proven_fingerprint(after.as_ref()), None);
    assert_eq!(before.proven_fingerprint(None), None);
}

/// #7605: the providers a host can prove usable are the CLIs it is logged in
/// to and the providers whose credential it holds; a probe that proved
/// nothing keeps the standing the CLI had in the list published before.
#[test]
fn host_launch_providers_are_the_logged_in_clis_and_the_configured_credentials() {
    use crate::vault::slots::Slot as Credential;
    use rsi_common::types::SessionProvider as P;
    let none = |_: Credential| false;
    let both = |_: LoginProvider| Some(true);
    assert_eq!(
        host_launch_providers(both, &[], none),
        vec![P::Claude, P::Codex, P::CodexAppServer]
    );
    assert_eq!(host_launch_providers(|_| Some(false), &[], none), vec![]);
    assert_eq!(host_launch_providers(|_| None, &[], none), vec![]);
    // Unknown keeps what was proven before; a proven logout does not.
    let before = [P::Claude, P::Codex, P::CodexAppServer, P::OpenRouter];
    assert_eq!(
        host_launch_providers(
            |cli| (cli == LoginProvider::Codex).then_some(false),
            &before,
            none
        ),
        vec![P::Claude]
    );
    // A credential lists its provider, and Harness through that route; the
    // list published before never keeps a credential the host lost.
    assert_eq!(
        host_launch_providers(
            |_| Some(false),
            &before,
            |slot| slot == Credential::Openrouter
        ),
        vec![P::OpenRouter, P::Harness]
    );
    assert_eq!(
        host_launch_providers(|_| Some(false), &[], |slot| slot == Credential::Pioneer),
        vec![P::Pioneer]
    );
    assert_eq!(
        host_launch_providers(|_| Some(false), &[], |slot| slot == Credential::Groq),
        vec![P::Harness]
    );
    assert_eq!(
        host_launch_providers(|_| Some(false), &[], |slot| slot == Credential::Serper),
        vec![]
    );
}

/// #7605: every login probe publishes the host's launch providers to the
/// store, where the launch gate reads them for a satellite seat with an empty
/// launch list. A timed-out probe keeps the proven login; a logout drops it.
#[tokio::test]
async fn a_login_probe_publishes_the_host_launch_providers() {
    use rsi_common::types::SessionProvider;
    struct Runner(Mutex<std::collections::VecDeque<ProbeRun>>);
    #[async_trait::async_trait]
    impl LoginProbeRunner for Runner {
        async fn run(&self, _: LoginProvider) -> ProbeRun {
            self.0.lock().unwrap().pop_front().unwrap()
        }
    }
    let reply = |logged_in: bool| ProbeRun::Exited {
        code: Some(0),
        stdout: serde_json::to_vec(&serde_json::json!({
            "loggedIn": logged_in, "authMethod": "claude.ai",
        }))
        .unwrap(),
        stderr: Vec::new(),
    };
    let runner = Arc::new(Runner(Mutex::new(std::collections::VecDeque::from([
        reply(true),
        ProbeRun::TimedOut,
        reply(false),
    ]))));
    let store = Arc::new(rsid_core::store_lock::Mutex::new(
        crate::store::Store::open_in_memory().unwrap(),
    ));
    let service = ProviderLoginService::new(runner, Duration::ZERO);
    service.set_billing_store(&store);
    let claude_listed = || async {
        use rsi_common::satellite_manager_policy::{
            HOST_LAUNCH_PROVIDERS_KEY, saved_host_providers,
        };
        let saved = store
            .lock()
            .await
            .get_daemon_setting(HOST_LAUNCH_PROVIDERS_KEY)
            .unwrap();
        saved_host_providers(saved.as_deref()).contains(&SessionProvider::Claude)
    };
    assert!(!claude_listed().await);
    for listed_after in [true, true, false] {
        service.refresh(LoginProvider::Claude).await;
        assert_eq!(claude_listed().await, listed_after);
    }
}
