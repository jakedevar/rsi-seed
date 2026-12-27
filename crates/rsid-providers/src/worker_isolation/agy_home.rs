//! #8895: `<sandbox>/.rsi-tmp/agy-home` is the `HOME` of an enforced Antigravity launch, holding an access-only copy of the operator's login.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use rsid_core::process_control::{CaptureError, CaptureLimits, capture_bounded};
use serde_json::{Map, Value};
use tokio::process::Command;

use super::claude_config::{
    self, LOGIN_MIN_REMAINING, SCRATCH_NAME, SEEDED_MARKER, SeedError, fs, read_capped,
};
use super::login_refresh::{
    LoginRefreshRunner, LoginRefresher, OperatorLogin, REFRESH_MIN_INTERVAL, REFRESH_TRIGGER, Read,
    RefreshRun, RefreshedLogin, Token, prepare_refresh_cwd,
};

pub(crate) const DIR_NAME: &str = "agy-home";
pub(crate) const GEMINI_DIR: &str = ".gemini";
pub(crate) const CLI_DIR: &str = "antigravity-cli";
pub(crate) const TOKEN: &str = "antigravity-oauth-token";
const SETTINGS: &str = "settings.json";
const MCP_CONFIG: &str = "mcp_config.json";
const CONVERSATIONS: &str = "conversations";
const SYSTEM_PROMPT: &str = "system.md";
const REFRESH_CWD: &str = "agy-login-refresh";
const MAX_TOKEN_BYTES: u64 = 1024 * 1024;
const MAX_CONVERSATION_BYTES: u64 = 256 * 1024 * 1024;
const UNREADABLE_REREAD_PAUSE: Duration = Duration::from_millis(25);

pub(crate) fn operator_cli_dir(home: &Path) -> PathBuf {
    home.join(GEMINI_DIR).join(CLI_DIR)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Access {
    pub bytes: Vec<u8>,
    pub expires_at_ms: i64,
}

/// # Errors
/// The file is not a JSON object, or holds no access token with a readable expiry.
pub(crate) fn access_only(source: &[u8]) -> Result<Access, String> {
    let value: Value = serde_json::from_slice(source)
        .map_err(|_| "the operator's Antigravity login file is not JSON".to_string())?;
    let field = |name: &str| {
        value
            .get("token")
            .and_then(|token| token.get(name))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let Some(access_token) = field("access_token") else {
        return Err("the operator's Antigravity login has no access token to copy".into());
    };
    let Some((expiry, expires_at)) = field("expiry").and_then(|expiry| {
        chrono::DateTime::parse_from_rfc3339(expiry)
            .ok()
            .map(|at| (expiry, at))
    }) else {
        return Err("the operator's Antigravity login has no readable token expiry".into());
    };
    let mut token = Map::new();
    token.insert("access_token".into(), access_token.into());
    token.insert("expiry".into(), expiry.into());
    if let Some(kind) = field("token_type") {
        token.insert("token_type".into(), kind.into());
    }
    let mut copy = Map::new();
    copy.insert("token".into(), Value::Object(token));
    if let Some(method) = value.get("auth_method").and_then(Value::as_str) {
        copy.insert("auth_method".into(), method.into());
    }
    Ok(Access {
        bytes: serde_json::to_vec(&Value::Object(copy))
            .map_err(|error| format!("cannot encode the Antigravity login copy: {error}"))?,
        expires_at_ms: expires_at.timestamp_millis(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConversationRefusal {
    TooLarge { file: PathBuf, bytes: u64 },
    NotRegular { file: PathBuf },
}

impl ConversationRefusal {
    #[must_use]
    pub(crate) const fn cause(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "conversation_too_large",
            Self::NotRegular { .. } => "conversation_not_regular",
        }
    }
}

impl std::fmt::Display for ConversationRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let cause = self.cause();
        match self {
            Self::TooLarge { file, bytes } => write!(
                f,
                "{cause}: {} holds {bytes} bytes, over the {MAX_CONVERSATION_BYTES} byte copy cap",
                file.display()
            )?,
            Self::NotRegular { file } => {
                write!(f, "{cause}: {} is not a regular file", file.display())?;
            }
        }
        f.write_str("; neither the conversation database nor its WAL was copied, so open and close this conversation with agy on the host to checkpoint it, or start a fresh session")
    }
}

fn read_login(operator_cli: &Path) -> Result<Option<Access>, String> {
    read_capped(&operator_cli.join(TOKEN), MAX_TOKEN_BYTES)?
        .map(|bytes| access_only(&bytes))
        .transpose()
}

fn require_remaining(expires_at_ms: i64, now_ms: i64) -> Result<(), String> {
    let remaining_ms = expires_at_ms.saturating_sub(now_ms);
    let min_ms = i64::try_from(LOGIN_MIN_REMAINING.as_millis()).unwrap_or(i64::MAX);
    if remaining_ms >= min_ms {
        return Ok(());
    }
    let state = if remaining_ms <= 0 {
        "has expired".to_string()
    } else {
        format!("expires in {}s", remaining_ms / 1000)
    };
    Err(format!(
        "the operator's Antigravity access token {state}, under the {}s a fenced launch needs; a fenced sandbox holds no refresh token, so refresh the operator's Antigravity login on the host (run agy there) and relaunch",
        LOGIN_MIN_REMAINING.as_secs()
    ))
}

// #8895: true when written; a copy holding a later token than `login` is never replaced.
fn place(cli: &fs::Dir, login: &Access) -> Result<bool, String> {
    let keep = cli.read(TOKEN, MAX_TOKEN_BYTES)?.is_some_and(|held| {
        access_only(&held).is_ok_and(|copy| {
            copy.bytes == held
                && (copy.bytes == login.bytes || copy.expires_at_ms > login.expires_at_ms)
        })
    });
    if !keep {
        cli.write(TOKEN, &login.bytes)?;
    }
    cli.restrict_file(TOKEN)?;
    Ok(!keep)
}

pub(crate) struct Seed<'a> {
    pub operator_cli: &'a Path,
    pub dir: &'a Path,
    pub now_ms: i64,
    pub working_dir: &'a Path,
    pub resume: Option<&'a str>,
    pub agent_mcp: Option<&'a Path>,
    // #9635: Register MCP under `identity::MCP_SERVER_NAME` ("seed-agent") with `args: ["--seed"]`.
    pub seed_agent_tools: bool,
    /// The Seed tool server's arguments.
    pub server_args: &'a [String],
    /// The operator's `HOME`, which the Seed tool server is given back.
    pub operator_home: &'a Path,
}

/// # Errors
/// [`SeedError::Login`] for an unusable operator login, [`SeedError::Refused`] for a resumed conversation that cannot be copied whole, [`SeedError::Prepare`] for a sandbox step.
pub(crate) fn seed_for_launch(seed: &Seed<'_>) -> Result<(), SeedError> {
    let mut login = read_login(seed.operator_cli);
    if !matches!(login, Ok(Some(_))) {
        std::thread::sleep(UNREADABLE_REREAD_PAUSE);
        login = read_login(seed.operator_cli);
    }
    let Some(login) = login.map_err(SeedError::Login)? else {
        return Err(SeedError::Login(format!(
            "the operator's Antigravity login {} is missing; a fenced Antigravity launch needs a file-stored login, so run agy on the host, sign in and relaunch",
            seed.operator_cli.join(TOKEN).display()
        )));
    };
    require_remaining(login.expires_at_ms, seed.now_ms).map_err(SeedError::Login)?;
    let (root, scratch, name) =
        claude_config::split_config_dir(seed.dir).map_err(SeedError::Prepare)?;
    let cli = fs::open_config_dir(root, scratch, name)
        .and_then(|home| home.ensure_dir(GEMINI_DIR))
        .and_then(|gemini| gemini.ensure_dir(CLI_DIR))
        .map_err(SeedError::Prepare)?;
    {
        let _guard = claude_config::login_copy_lock();
        place(&cli, &login).map_err(SeedError::Prepare)?;
        if !cli.exists(SEEDED_MARKER).map_err(SeedError::Prepare)? {
            cli.write(SEEDED_MARKER, b"").map_err(SeedError::Prepare)?;
        }
        claude_config::note_seeded(root);
    }
    if !cli.exists(SETTINGS).map_err(SeedError::Prepare)? {
        let settings = serde_json::json!({
            "trustedWorkspaces": [seed.working_dir.to_string_lossy()],
        });
        cli.write(SETTINGS, settings.to_string().as_bytes())
            .map_err(SeedError::Prepare)?;
    }
    if let Some(gateway) = seed.agent_mcp {
        let gemini =
            fs::open_chain(root, &[scratch, name, GEMINI_DIR], None).map_err(SeedError::Prepare)?;
        let config = gemini.ensure_dir("config").map_err(SeedError::Prepare)?;
        // #9025: the tree can write this file, so a broken one is moved aside, never a refusal of every later launch.
        let usable = match config.read(MCP_CONFIG, MAX_TOKEN_BYTES) {
            Ok(Some(bytes)) => serde_json::from_slice::<Value>(&bytes)
                .ok()
                .filter(|value| {
                    value
                        .as_object()
                        .is_some_and(|object| object.get("mcpServers").is_none_or(Value::is_object))
                }),
            _ => None,
        };
        let mut value = match usable {
            Some(value) => value,
            None => {
                if config.exists(MCP_CONFIG).map_err(SeedError::Prepare)? {
                    let backup = format!("{MCP_CONFIG}.rsi-backup-{}", seed.now_ms);
                    config
                        .rename(MCP_CONFIG, &backup)
                        .map_err(SeedError::Prepare)?;
                }
                serde_json::json!({})
            }
        };
        // #9635: Seed launches register MCP under `identity::MCP_SERVER_NAME` ("seed-agent") with `args: ["--seed"]`.
        if seed.seed_agent_tools {
            // agy hands a tool server its own environment under this `env`. Its
            // `HOME` lies inside the seed home, which would then appear to hold
            // an old harness home, and the server would refuse to start.
            value["mcpServers"][rsi_common::identity::MCP_SERVER_NAME] = serde_json::json!({
                "command": gateway,
                "args": seed.server_args,
                "env": {"HOME": seed.operator_home},
                "disabled": false,
            });
        } else {
            value["mcpServers"]["rsi-agent"] =
                serde_json::json!({"command": gateway, "disabled": false});
        }
        config
            .write(MCP_CONFIG, value.to_string().as_bytes())
            .map_err(SeedError::Prepare)?;
    }
    if let Some(id) = seed.resume {
        copy_conversation(seed.operator_cli, &cli, id)?;
    }
    Ok(())
}

// #8915: `Ok(None)` means missing only, so an unusable half of a conversation never reads as absent.
fn read_conversation_file(path: &Path) -> Result<Option<Vec<u8>>, SeedError> {
    let failed = |error: std::io::Error| -> Result<Option<Vec<u8>>, SeedError> {
        match error.kind() {
            std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(SeedError::Prepare(format!("{}: {error}", path.display()))),
        }
    };
    let refused = |refusal: ConversationRefusal| -> Result<Option<Vec<u8>>, SeedError> {
        Err(SeedError::Refused(refusal.to_string()))
    };
    let too_large = |bytes: u64| {
        refused(ConversationRefusal::TooLarge {
            file: path.to_path_buf(),
            bytes,
        })
    };
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        // #8916: a dangling symlink is a non-regular file, not a missing one.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && path.symlink_metadata().is_ok() =>
        {
            return refused(ConversationRefusal::NotRegular {
                file: path.to_path_buf(),
            });
        }
        Err(error) => return failed(error),
    };
    if !meta.is_file() {
        return refused(ConversationRefusal::NotRegular {
            file: path.to_path_buf(),
        });
    }
    if meta.len() > MAX_CONVERSATION_BYTES {
        return too_large(meta.len());
    }
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() as u64 > MAX_CONVERSATION_BYTES => too_large(bytes.len() as u64),
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) => failed(error),
    }
}

// #8895: a conversation started before `enforce` lives in the shared dir; only the resumed one is copied.
fn copy_conversation(operator_cli: &Path, cli: &fs::Dir, id: &str) -> Result<(), SeedError> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Ok(());
    }
    let database = format!("{id}.db");
    let source = operator_cli.join(CONVERSATIONS);
    if source
        .join(&database)
        .symlink_metadata()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let target = cli.ensure_dir(CONVERSATIONS).map_err(SeedError::Prepare)?;
    if target.exists(&database).map_err(SeedError::Prepare)? {
        return Ok(());
    }
    let wal = format!("{database}-wal");
    // #8915: both are read before either is written; the WAL first, as a checkpoint moves it into the database.
    let wal_bytes = read_conversation_file(&source.join(&wal))?;
    let Some(database_bytes) = read_conversation_file(&source.join(&database))? else {
        return Ok(());
    };
    match &wal_bytes {
        Some(bytes) => target.write(&wal, bytes),
        None => target.remove(&wal).map(drop),
    }
    .map_err(SeedError::Prepare)?;
    if let Err(detail) = target.write(&database, &database_bytes) {
        let _ = target.remove(&wal);
        return Err(SeedError::Prepare(detail));
    }
    Ok(())
}

/// # Errors
/// The per-sandbox home cannot be opened without following a link.
pub(crate) fn write_system_prompt(dir: &Path, prompt: &str) -> Result<PathBuf, String> {
    let (root, scratch, name) = claude_config::split_config_dir(dir)?;
    fs::open_chain(root, &[scratch], Some(name))?.write(SYSTEM_PROMPT, prompt.as_bytes())?;
    Ok(dir.join(SYSTEM_PROMPT))
}

// #8895: moving `HOME` must not lose the operator's toolchain or git identity.
pub(crate) fn redirect_home(
    cmd: &mut Command,
    operator_home: &Path,
    data_dir: &Path,
    dir: &Path,
    lookup: &dyn Fn(&str) -> Option<OsString>,
) {
    for (name, below) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let path = operator_home.join(below);
        if lookup(name).is_none() && path.is_dir() {
            cmd.env(name, path);
        }
    }
    if lookup("GIT_CONFIG_GLOBAL").is_none() {
        let xdg = lookup("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| operator_home.join(".config"));
        if let Some(path) = [operator_home.join(".gitconfig"), xdg.join("git/config")]
            .into_iter()
            .find(|path| path.is_file())
        {
            cmd.env("GIT_CONFIG_GLOBAL", path);
        }
    }
    // #9025: `scripts/repo-guard` finds the shared guard cache here once `HOME` moves.
    if lookup("SEED_HOME_DIR").is_none() {
        cmd.env("SEED_HOME_DIR", data_dir);
    }
    for name in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ] {
        cmd.env_remove(name);
    }
    cmd.env("HOME", dir)
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1");
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgyLoginSweep {
    pub removed: u64,
    pub refreshed: u64,
    pub expired: u64,
    pub held: u64,
    pub errors: u64,
}

pub(crate) fn sweep_with(
    mode: WorkerFsIsolationMode,
    roots: &BTreeMap<&PathBuf, bool>,
    operator_cli: Option<&Path>,
    now_ms: i64,
) -> AgyLoginSweep {
    let enforce = mode == WorkerFsIsolationMode::Enforce;
    let usable = operator_cli
        .filter(|_| enforce)
        .and_then(|dir| read_login(dir).ok().flatten())
        .filter(|login| login.expires_at_ms > now_ms);
    let mut report = AgyLoginSweep::default();
    for (root, any_live) in roots {
        let names = [SCRATCH_NAME, DIR_NAME, GEMINI_DIR, CLI_DIR];
        let outcome = fs::open_existing(root, &names).and_then(|cli| {
            let Some(cli) = cli else {
                return Ok(());
            };
            let _guard = claude_config::login_copy_lock();
            if !cli.exists(SEEDED_MARKER)? {
                return Ok(());
            }
            cli.restrict_dir()?;
            if !(enforce && (*any_live || claude_config::seeded_recently(root))) {
                report.removed += u64::from(cli.remove(TOKEN)?);
                cli.remove(SEEDED_MARKER)?;
                return Ok(());
            }
            if let Some(login) = &usable {
                report.refreshed += u64::from(place(&cli, login)?);
                return Ok(());
            }
            let keep = cli.read(TOKEN, MAX_TOKEN_BYTES)?.is_some_and(|held| {
                access_only(&held)
                    .is_ok_and(|copy| copy.bytes == held && copy.expires_at_ms > now_ms)
            });
            if keep {
                cli.restrict_file(TOKEN)?;
                report.held += 1;
            } else if cli.exists(TOKEN)? {
                report.expired += u64::from(cli.remove(TOKEN)?);
            }
            Ok(())
        });
        if let Err(detail) = outcome {
            report.errors += 1;
            tracing::warn!(root = %root.display(), %detail, "worker_fs_isolation could not reach a sandbox Antigravity login copy");
        }
    }
    report
}

pub(crate) struct AgyTokenFile {
    operator_cli: PathBuf,
}

impl AgyTokenFile {
    fn operator() -> Option<Self> {
        if cfg!(any(test, feature = "test-seam")) {
            return None;
        }
        super::anchors().map(|anchors| Self {
            operator_cli: operator_cli_dir(&anchors.home),
        })
    }
}

impl OperatorLogin for AgyTokenFile {
    fn read(&self) -> Read {
        match read_login(&self.operator_cli) {
            Ok(Some(login)) => Read::Access(Token {
                expires_at_ms: login.expires_at_ms,
                trigger: REFRESH_TRIGGER,
            }),
            Ok(None) => Read::NoAccount,
            Err(_) => Read::Unreadable,
        }
    }
}

// #8895: `agy models` is the operator's own unfenced CLI; it refreshes a due token and asks no model.
struct AgyRefreshRunner {
    cwd: PathBuf,
}

fn refresh_command(binary: &Path, cwd: &Path) -> std::io::Result<Command> {
    prepare_refresh_cwd(cwd)?;
    let mut command = Command::new(binary);
    command
        .arg("models")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1")
        .env(
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::process_ownership_namespace(),
        );
    crate::vault::scrub_credential_env(&mut command);
    Ok(command)
}

#[async_trait::async_trait]
impl LoginRefreshRunner for AgyRefreshRunner {
    async fn run(&self) -> RefreshRun {
        if crate::offline::is_offline() {
            return RefreshRun::Offline;
        }
        let binary = tokio::task::spawn_blocking(|| {
            crate::provider_cli::resolve_any(&["agy", "antigravity", "antigravity-cli"])
        })
        .await
        .ok()
        .flatten();
        let Some(binary) = binary else {
            return RefreshRun::Unavailable;
        };
        let command = match refresh_command(&binary, &self.cwd) {
            Ok(command) => command,
            Err(error) => {
                tracing::warn!(%error, cwd = %self.cwd.display(), "worker_fs_isolation Antigravity login refresh: no working directory");
                return RefreshRun::Unavailable;
            }
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        match capture_bounded(command, CaptureLimits::catalog(), &cancel).await {
            Ok(output) => RefreshRun::Exited {
                code: output.status.code(),
            },
            Err(CaptureError::ExecutionTimedOut) => RefreshRun::TimedOut,
            Err(_) => RefreshRun::Unavailable,
        }
    }
}

pub(crate) async fn run_agy_login_refresh_loop() {
    let Some(login) = AgyTokenFile::operator() else {
        return;
    };
    let cwd = super::anchors()
        .map_or_else(std::env::temp_dir, |anchors| anchors.data_dir)
        .join(REFRESH_CWD);
    let refresher = LoginRefresher::new(
        RefreshedLogin::Antigravity,
        Arc::new(AgyRefreshRunner { cwd }),
        REFRESH_MIN_INTERVAL,
    );
    loop {
        if super::mode() == WorkerFsIsolationMode::Enforce {
            let _ = refresher.tick(&login).await;
        }
        tokio::time::sleep(super::login_copy::SWEEP_INTERVAL).await;
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    const NOW_MS: i64 = 1_795_000_000_000;

    fn login(expires_at_ms: i64, access: &str) -> String {
        let expiry = chrono::DateTime::from_timestamp_millis(expires_at_ms)
            .unwrap()
            .to_rfc3339();
        serde_json::json!({
            "token": {
                "access_token": access,
                "token_type": "Bearer",
                "refresh_token": "operator-refresh",
                "expiry": expiry,
            },
            "auth_method": "consumer",
            "id_token_email": "someone@example.invalid",
        })
        .to_string()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        operator_cli: PathBuf,
        sandbox: PathBuf,
        home: PathBuf,
    }

    impl Fixture {
        fn new(expires_at_ms: i64) -> Self {
            Self::in_dir(tempfile::tempdir().unwrap(), expires_at_ms)
        }

        fn in_dir(dir: tempfile::TempDir, expires_at_ms: i64) -> Self {
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let operator_cli = operator_cli_dir(&root.join("operator"));
            let sandbox = root.join("sandbox");
            std::fs::create_dir_all(operator_cli.join(CONVERSATIONS)).unwrap();
            std::fs::create_dir_all(sandbox.join(SCRATCH_NAME)).unwrap();
            std::fs::write(operator_cli.join(TOKEN), login(expires_at_ms, "access-1")).unwrap();
            let home = sandbox.join(SCRATCH_NAME).join(DIR_NAME);
            Self {
                _dir: dir,
                operator_cli,
                sandbox,
                home,
            }
        }

        fn seed(&self, resume: Option<&str>) -> Result<(), SeedError> {
            self.seed_with(resume, Some(Path::new("/example/seed-agent-mcp")))
        }

        fn seed_with(
            &self,
            resume: Option<&str>,
            agent_mcp: Option<&Path>,
        ) -> Result<(), SeedError> {
            self.seed_with_mode(resume, agent_mcp, false)
        }

        // #9635: Seed fixture helper supporting `seed_agent_tools` toggle.
        fn seed_with_mode(
            &self,
            resume: Option<&str>,
            agent_mcp: Option<&Path>,
            seed_agent_tools: bool,
        ) -> Result<(), SeedError> {
            seed_for_launch(&Seed {
                operator_cli: &self.operator_cli,
                dir: &self.home,
                now_ms: NOW_MS,
                working_dir: &self.sandbox,
                resume,
                agent_mcp,
                seed_agent_tools,
                server_args: &["--seed".to_string()],
                operator_home: &self.sandbox.with_file_name("operator"),
            })
        }

        fn copy(&self) -> PathBuf {
            operator_cli_dir(&self.home).join(TOKEN)
        }

        fn sweep(&self, mode: WorkerFsIsolationMode, live: bool) -> AgyLoginSweep {
            let roots = BTreeMap::from([(&self.sandbox, live)]);
            sweep_with(mode, &roots, Some(&self.operator_cli), NOW_MS)
        }
    }

    #[test]
    fn seed_installs_agent_mcp_and_preserves_other_servers() {
        let fixture = Fixture::new(NOW_MS + 3_600_000);
        fixture.seed(None).unwrap();
        let path = fixture.home.join(".gemini/config/mcp_config.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["mcpServers"]["other"] = serde_json::json!({"command": "/example/other"});
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        fixture.seed(None).unwrap();
        let config: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            config["mcpServers"]["rsi-agent"]["command"],
            "/example/seed-agent-mcp"
        );
        assert_eq!(config["mcpServers"]["rsi-agent"]["disabled"], false);
        assert_eq!(config["mcpServers"]["other"]["command"], "/example/other");
    }

    // #9025
    #[test]
    fn a_tokenless_seed_leaves_the_mcp_config_alone() {
        let fixture = Fixture::new(NOW_MS + 3_600_000);
        let config = fixture.home.join(".gemini/config");
        fixture.seed_with(None, None).unwrap();
        assert!(!config.join(MCP_CONFIG).exists());
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join(MCP_CONFIG), "not json").unwrap();
        fixture.seed_with(None, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(config.join(MCP_CONFIG)).unwrap(),
            "not json"
        );
    }

    // #9025
    #[test]
    fn a_broken_mcp_config_is_backed_up_and_rewritten() {
        type Plant = fn(&Path);
        let plants: [Plant; 5] = [
            |path| std::fs::write(path, "not json").unwrap(),
            |path| std::fs::write(path, "[1]").unwrap(),
            |path| std::fs::write(path, r#"{"mcpServers":7}"#).unwrap(),
            |path| std::fs::create_dir(path).unwrap(),
            |path| std::os::unix::fs::symlink("/nonexistent/elsewhere", path).unwrap(),
        ];
        for (index, plant) in plants.into_iter().enumerate() {
            let fixture = Fixture::new(NOW_MS + 3_600_000);
            let config = fixture.home.join(".gemini/config");
            std::fs::create_dir_all(&config).unwrap();
            plant(&config.join(MCP_CONFIG));
            fixture.seed(None).unwrap();
            let written: Value =
                serde_json::from_slice(&std::fs::read(config.join(MCP_CONFIG)).unwrap()).unwrap();
            assert_eq!(
                written["mcpServers"]["rsi-agent"]["command"], "/example/seed-agent-mcp",
                "case {index}"
            );
            let backup = config.join(format!("{MCP_CONFIG}.rsi-backup-{NOW_MS}"));
            assert!(std::fs::symlink_metadata(backup).is_ok(), "case {index}");
        }
    }

    // #9025
    #[test]
    fn a_moved_home_keeps_naming_the_daemon_data_dir() {
        let mut cmd = Command::new("agy");
        redirect_home(
            &mut cmd,
            Path::new("/example/op"),
            Path::new("/example/op/.rsi"),
            Path::new("/x"),
            &|_| None,
        );
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            envs.contains(&(
                std::ffi::OsStr::new("SEED_HOME_DIR"),
                Some(std::ffi::OsStr::new("/example/op/.rsi"))
            )),
            "{envs:?}"
        );
    }

    // #9025
    #[test]
    fn a_moved_home_leaves_a_custom_data_dir_in_place() {
        let mut cmd = Command::new("agy");
        cmd.env("SEED_HOME_DIR", "/example/data");
        redirect_home(
            &mut cmd,
            Path::new("/example/op"),
            Path::new("/example/op/.rsi"),
            Path::new("/x"),
            &|name| (name == "SEED_HOME_DIR").then(|| OsString::from("/example/data")),
        );
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            envs.contains(&(
                std::ffi::OsStr::new("SEED_HOME_DIR"),
                Some(std::ffi::OsStr::new("/example/data"))
            )),
            "{envs:?}"
        );
    }

    #[test]
    fn the_seeded_copy_holds_the_access_token_and_nothing_to_refresh_it() {
        let fixture = Fixture::new(NOW_MS + 3_600_000);
        std::fs::write(fixture.operator_cli.join("conversations/abc-1.db"), "db").unwrap();
        std::fs::write(fixture.operator_cli.join("conversations/other.db"), "no").unwrap();
        fixture.seed(Some("abc-1")).unwrap();
        let copy: Value = serde_json::from_slice(&std::fs::read(fixture.copy()).unwrap()).unwrap();
        assert_eq!(copy["token"]["access_token"], "access-1");
        assert_eq!(copy["auth_method"], "consumer");
        let mut keys: Vec<&str> = copy["token"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["access_token", "expiry", "token_type"]);
        assert_eq!(copy.as_object().unwrap().len(), 2);
        let conversations = operator_cli_dir(&fixture.home).join(CONVERSATIONS);
        let copied: Vec<_> = std::fs::read_dir(conversations)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(copied, ["abc-1.db"]);
    }

    #[test]
    fn a_missing_or_expiring_login_refuses_the_seed() {
        let expiring = Fixture::new(NOW_MS + 60_000);
        assert!(matches!(expiring.seed(None), Err(SeedError::Login(_))));
        let missing = Fixture::new(NOW_MS + 3_600_000);
        std::fs::remove_file(missing.operator_cli.join(TOKEN)).unwrap();
        assert!(matches!(missing.seed(None), Err(SeedError::Login(_))));
    }

    #[test]
    fn the_sweep_follows_the_operator_login_and_removes_finished_copies() {
        let fixture = Fixture::new(NOW_MS + 3_600_000);
        fixture.seed(None).unwrap();
        std::fs::write(
            fixture.operator_cli.join(TOKEN),
            login(NOW_MS + 7_200_000, "access-2"),
        )
        .unwrap();
        let report = fixture.sweep(WorkerFsIsolationMode::Enforce, true);
        assert_eq!(report.refreshed, 1, "{report:?}");
        let copy: Value = serde_json::from_slice(&std::fs::read(fixture.copy()).unwrap()).unwrap();
        assert_eq!(copy["token"]["access_token"], "access-2");
        let report = fixture.sweep(WorkerFsIsolationMode::Off, true);
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(!fixture.copy().exists());
    }

    fn oversized(path: &Path) {
        std::fs::File::create(path)
            .unwrap()
            .set_len(MAX_CONVERSATION_BYTES + 1)
            .unwrap();
    }

    fn copied(fixture: &Fixture) -> Vec<String> {
        let mut names: Vec<_> =
            std::fs::read_dir(operator_cli_dir(&fixture.home).join(CONVERSATIONS))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
        names.sort_unstable();
        names
    }

    fn refusal(fixture: &Fixture) -> String {
        match fixture.seed(Some("abc-1")) {
            Err(SeedError::Refused(detail)) => detail,
            other => panic!("expected a typed refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_conversation_is_copied_with_its_wal_or_not_at_all() {
        for (large, small) in [("abc-1.db-wal", "abc-1.db"), ("abc-1.db", "abc-1.db-wal")] {
            let fixture = Fixture::new(NOW_MS + 3_600_000);
            let source = fixture.operator_cli.join(CONVERSATIONS);
            std::fs::write(source.join(small), "small").unwrap();
            oversized(&source.join(large));
            let detail = refusal(&fixture);
            assert!(detail.starts_with("conversation_too_large: "), "{detail}");
            assert!(detail.contains(large), "{detail}");
            assert_eq!(copied(&fixture), Vec::<String>::new());
        }
        let fixture = Fixture::new(NOW_MS + 3_600_000);
        let source = fixture.operator_cli.join(CONVERSATIONS);
        std::fs::write(source.join("abc-1.db"), "db").unwrap();
        std::fs::create_dir(source.join("abc-1.db-wal")).unwrap();
        let detail = refusal(&fixture);
        assert!(detail.starts_with("conversation_not_regular: "), "{detail}");
        assert_eq!(copied(&fixture), Vec::<String>::new());

        std::fs::remove_dir(source.join("abc-1.db-wal")).unwrap();
        std::fs::write(source.join("abc-1.db-wal"), "wal").unwrap();
        fixture.seed(Some("abc-1")).unwrap();
        assert_eq!(copied(&fixture), ["abc-1.db", "abc-1.db-wal"]);
    }

    #[test]
    fn a_non_regular_conversation_database_is_refused_not_skipped_8916() {
        let fixture = Fixture::new(NOW_MS + 3_600_000);
        fixture.seed(Some("abc-1")).unwrap();
        assert!(!operator_cli_dir(&fixture.home).join(CONVERSATIONS).exists());

        let database = fixture.operator_cli.join(CONVERSATIONS).join("abc-1.db");
        std::fs::create_dir(&database).unwrap();
        let detail = refusal(&fixture);
        assert!(detail.starts_with("conversation_not_regular: "), "{detail}");

        std::fs::remove_dir(&database).unwrap();
        std::os::unix::fs::symlink("absent", &database).unwrap();
        let detail = refusal(&fixture);
        assert!(detail.starts_with("conversation_not_regular: "), "{detail}");
        assert_eq!(copied(&fixture), Vec::<String>::new());
    }

    #[test]
    fn the_refresh_runs_in_an_empty_directory_with_auto_update_off() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join(REFRESH_CWD);
        let command = refresh_command(Path::new("agy"), &cwd).unwrap();
        let command = command.as_std();
        assert_eq!(command.get_current_dir(), Some(cwd.as_path()));
        assert_eq!(std::fs::read_dir(&cwd).unwrap().count(), 0);
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["models"]);
        assert!(command.get_envs().any(|(name, value)| {
            name == "AGY_CLI_DISABLE_AUTO_UPDATE" && value == Some(std::ffi::OsStr::new("1"))
        }));
    }

    #[test]
    fn an_unusable_operator_login_holds_only_an_access_only_copy() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new(NOW_MS + 3_600_000);
        fixture.seed(None).unwrap();
        std::fs::remove_file(fixture.operator_cli.join(TOKEN)).unwrap();
        let sweep = || fixture.sweep(WorkerFsIsolationMode::Enforce, true);

        std::fs::set_permissions(fixture.copy(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let report = sweep();
        assert_eq!((report.held, report.expired), (1, 0), "{report:?}");
        let mode = std::fs::metadata(fixture.copy())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        let widened = login(NOW_MS + 3_600_000, "access-1");
        let oversize = vec![b' '; usize::try_from(MAX_TOKEN_BYTES).unwrap() + 1];
        for planted in [widened.into_bytes(), oversize] {
            std::fs::write(fixture.copy(), planted).unwrap();
            let report = sweep();
            assert_eq!((report.held, report.expired), (0, 1), "{report:?}");
            assert!(!fixture.copy().exists());
        }

        std::os::unix::fs::symlink("elsewhere", fixture.copy()).unwrap();
        let report = sweep();
        assert_eq!((report.held, report.expired), (0, 1), "{report:?}");
        assert!(fixture.copy().symlink_metadata().is_err());

        let report = sweep();
        assert_eq!(report, AgyLoginSweep::default());
    }

    // #9635: Verify `seed_agent_tools: true` registers `mcpServers["seed-agent"]` with `args: ["--seed"]`.
    #[test]
    fn seed_agent_tools_registers_seed_agent_mcp_server_with_seed_flag() {
        let fixture = Fixture::new(NOW_MS + 3_600_000);
        fixture
            .seed_with_mode(None, Some(Path::new("/example/seed-agent-mcp")), true)
            .unwrap();
        let path = fixture.home.join(".gemini/config/mcp_config.json");
        let config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let seed_entry = &config["mcpServers"][rsi_common::identity::MCP_SERVER_NAME];
        assert_eq!(seed_entry["command"], "/example/seed-agent-mcp");
        assert_eq!(seed_entry["args"], serde_json::json!(["--seed"]));
        assert_eq!(seed_entry["disabled"], false);
        assert!(config["mcpServers"].get("rsi-agent").is_none());
    }

    // agy starts a tool server with its own environment, `HOME` included, and lays the entry's `env` on top.
    #[test]
    fn the_seed_tool_server_accepts_a_seed_home_that_holds_the_agy_home() {
        // A job's TMPDIR can be inside the old harness, where check_home must refuse.
        let dir = ["/tmp", "/var/tmp", "/dev/shm"]
            .into_iter()
            .find_map(|base| tempfile::tempdir_in(base).ok())
            .expect("scratch outside the harness");
        let fixture = Fixture::in_dir(dir, NOW_MS + 3_600_000);
        fixture
            .seed_with_mode(None, Some(Path::new("/example/seed-agent-mcp")), true)
            .unwrap();
        let path = fixture.home.join(".gemini/config/mcp_config.json");
        let config: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let server_home =
            config["mcpServers"][rsi_common::identity::MCP_SERVER_NAME]["env"]["HOME"]
                .as_str()
                .map_or_else(|| fixture.home.clone(), PathBuf::from);
        let operator_home = fixture.sandbox.with_file_name("operator");
        assert_eq!(server_home, operator_home);
        // As in a live session, the sandbox and so the agy home are inside the seed home.
        rsi_common::identity::check_home(&fixture.sandbox, None, &[operator_home, server_home])
            .expect("the tool server accepts the seed home");
    }
}
