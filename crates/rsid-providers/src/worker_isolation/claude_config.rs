//! The per-sandbox Claude config dir of an `enforce` launch (hub #6679,
//! absorbing #6669; the login copy hardened by hub #6921).
//!
//! The shared `~/.claude` and `~/.claude.json` hold `settings.json` hooks,
//! `mcpServers` commands, `CLAUDE.md`, commands and plugins that the
//! operator's own, unfenced Claude Code executes, so a fenced worker must not
//! write them; and the CLI saves `~/.claude.json` by a temp file and rename
//! in `$HOME`, which no grant can allow without exposing the home directory.
//! An enforced Claude launch therefore runs on its own `CLAUDE_CONFIG_DIR`,
//! `<sandbox>/.rsi-tmp/claude-config` (inside the sandbox's private,
//! git-excluded scratch, which survives target reclamation, #6091). The CLI
//! then keeps `.claude.json`, its transcripts and its credentials there, and
//! only processes inside this sandbox's fence ever read that config.
//!
//! The daemon seeds it before every enforced launch, outside the fence:
//!
//! - `.credentials.json`: an access-only copy of the operator's login (hub
//!   #6921): the `claudeAiOauth` access token, its `expiresAt` and the
//!   plan metadata in [`LOGIN_KEPT`], never the refresh token or any other
//!   field. The operator's own login stays the only one that can refresh, so
//!   no fenced turn can rotate the refresh token out from under the operator
//!   or another sandbox. A launch whose operator token has less than
//!   [`LOGIN_MIN_REMAINING`] left is refused with
//!   `worker_fs_isolation_login_expiring` instead of starting a turn that
//!   would lose its login part-way; so is a launch on the operator's account
//!   login while the operator's credentials file is missing (after one
//!   re-read) and the sandbox holds no copy with that much left (hub #7017;
//!   an operator whose `.claude.json` names no account, or a launch on
//!   another route, is admitted as before). The daemon (`live_copy`) keeps a
//!   running sandbox's copy current with the operator's login and removes it
//!   when the run ends. Nothing is ever written back to the operator's file.
//! - `settings.json`: the operator's user settings without `hooks` and
//!   `statusLine` (their commands live in the shared `~/.claude`, which the
//!   fence does not grant; RSI's own hooks arrive through `--settings`).
//! - `.claude.json`: once, a minimal state (onboarding and account identity
//!   keys only), never the operator's project history.
//! #9023: A resumed manager needs its selected transcript under the project key of its private working directory.
//!
//! Every sandbox-side read and write is bound to directory descriptors (hub
//! #6921): the sandbox root is opened `O_DIRECTORY|O_NOFOLLOW` (its ancestors
//! lie under the sandbox base, which no worker can write), then `.rsi-tmp`,
//! `claude-config` and `projects/<key>` are each opened relative to their
//! parent with `O_NOFOLLOW`, and files are written through a fresh
//! `O_EXCL|O_NOFOLLOW` temp file `renameat`-ed into place, as
//! `execution_scratch.rs` does for the scratch. A process in the sandbox that
//! swaps a directory for a symlink between two steps therefore fails the
//! seed (a named refusal) instead of redirecting a daemon write. The
//! launch's grant of the dir is re-checked by `host::launch_inputs` (the dir
//! must resolve to itself inside the sandbox) and by the renderer.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// The dir's name inside the sandbox scratch (`TMPDIR`).
pub(crate) const DIR_NAME: &str = "claude-config";
/// The sandbox scratch dir name below the sandbox root
/// (`SandboxExecutionScratch::temp`).
pub(crate) const SCRATCH_NAME: &str = ".rsi-tmp";
/// The CLI's own temp root. It ignores `TMPDIR` for its per-user files and
/// keeps them under `/tmp/claude-<uid>`, shared with the operator's sessions
/// and outside the fence, unless this names another directory (#9736).
pub(crate) const CLI_TMPDIR_ENV: &str = "CLAUDE_CODE_TMPDIR";
/// The directory [`CLI_TMPDIR_ENV`] names inside the session's `TMPDIR`,
/// short because the CLI puts Unix sockets below it, and a name no build or
/// model makes by accident: a file there refuses the launch.
pub(crate) const CLI_TMPDIR_NAME: &str = ".rsi-cc";

pub(crate) const CREDENTIALS: &str = ".credentials.json";
/// Written by the seed next to an access-only login copy (hub #6933): this
/// sandbox was seeded under `enforce`, so the login-copy sweep may recreate a
/// copy it withdrew while the operator's login was unusable. Removed with the
/// copy when the sandbox's sessions end or the mode leaves `enforce`.
pub(crate) const SEEDED_MARKER: &str = ".rsi-login-seeded";
const SETTINGS: &str = "settings.json";
const STATE: &str = ".claude.json";
const PROJECTS: &str = "projects";
/// The `.claude.json` keys a fresh per-sandbox state carries.
const STATE_KEYS: &[&str] = &[
    "oauthAccount",
    "userID",
    "hasCompletedOnboarding",
    "lastOnboardingVersion",
];
/// `settings.json` keys dropped from the copy: they run commands from the
/// shared config dir.
const SETTINGS_DROPPED: &[&str] = &["hooks", "statusLine"];
/// The `claudeAiOauth` fields an access-only login copy keeps (hub #6921):
/// the access token, its expiry and the plan metadata the CLI reads. The
/// refresh token, its expiry and any field not named here stay with the
/// operator.
pub(crate) const LOGIN_KEPT: &[&str] = &[
    "accessToken",
    "expiresAt",
    "scopes",
    "subscriptionType",
    "subscriptionTypeSource",
    "rateLimitTier",
];
/// The least lifetime the operator's access token must have left for an
/// enforced launch to be seeded with it (hub #6921). Below it the launch is
/// refused with `worker_fs_isolation_login_expiring`. Six minutes (hub
/// #6928): just above the daemon's refresh trigger
/// (`login_refresh::REFRESH_TRIGGER`, 290 s), so a turn launched at the floor
/// is still running when the daemon refreshes the operator's login and the
/// login-copy sweep carries the new token into its sandbox.
pub(crate) const LOGIN_MIN_REMAINING: Duration = Duration::from_secs(6 * 60);
/// Largest config file copied.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
/// Largest transcript copied for a resume.
const MAX_TRANSCRIPT_BYTES: u64 = 256 * 1024 * 1024;

/// The operator's Claude config the seed reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Master {
    pub(crate) dir: PathBuf,
    pub(crate) state_file: PathBuf,
}

impl Master {
    /// `$CLAUDE_CONFIG_DIR` (with `.claude.json` inside it) when the daemon
    /// has one, else `~/.claude` and `~/.claude.json`.
    pub(crate) fn resolve(home: &Path, configured: Option<PathBuf>) -> Self {
        Self::resolve_with_optional_home(Some(home), configured)
            .expect("a home directory is supplied")
    }

    fn resolve_with_optional_home(
        home: Option<&Path>,
        configured: Option<PathBuf>,
    ) -> Option<Self> {
        match configured.filter(|dir| dir.is_absolute()) {
            Some(dir) => Some(Self {
                state_file: dir.join(STATE),
                dir,
            }),
            None => home.map(|home| Self {
                dir: home.join(".claude"),
                state_file: home.join(STATE),
            }),
        }
    }

    /// The operator's login as a fenced sandbox may hold it ([`access_only`]).
    /// On macOS the newer of the file and the CLI's Keychain item
    /// (`claude_keychain`).
    pub(crate) fn login(&self) -> Result<Login, String> {
        super::claude_keychain::login(self).0
    }

    pub(super) fn file_login(&self) -> Result<Login, String> {
        let bytes = read_capped(&self.dir.join(CREDENTIALS), MAX_CONFIG_BYTES)?;
        access_only(bytes.as_deref())
    }

    /// True when the operator's `.claude.json` names a Claude account login
    /// (`oauthAccount`), so a missing credentials file is not an API-key
    /// operator's normal state (hub #7017). Reads no credential; an
    /// unreadable state is not taken as an account login.
    pub(crate) fn names_account_login(&self) -> bool {
        read_capped(&self.state_file, MAX_CONFIG_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|state| {
                state
                    .get("oauthAccount")
                    .is_some_and(serde_json::Value::is_object)
            })
    }
}

pub fn claude_master_config_dir(
    home: Option<&Path>,
    configured: Option<PathBuf>,
) -> Option<PathBuf> {
    Master::resolve_with_optional_home(home, configured).map(|master| master.dir)
}

/// Launch environment variables that give a Claude launch a route other
/// than the operator's account login (Bedrock, Vertex or Foundry, an API key
/// or another token): such a launch does not need the account login (hub
/// #7017).
pub(crate) const NON_ACCOUNT_ROUTE_ENV: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// How long the seed waits before its one re-read of a missing credentials
/// file on an account-login launch (hub #7017): the CLI replaces the file by
/// rename, so a missing file is at most a fallback write in progress.
const MISSING_LOGIN_REREAD_PAUSE: Duration = Duration::from_millis(25);

/// Why a seed failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SeedError {
    /// The operator's login has no usable access token or expires too soon
    /// (`worker_fs_isolation_login_expiring`).
    Login(String),
    /// The dir could not be prepared (a planted symlink, an I/O error).
    Prepare(String),
    /// #7714: the operator's login is of a kind never copied into a fenced sandbox.
    Refused(String),
}

/// What the operator's login gives a fenced sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Login {
    /// No credentials file (or one that is not a regular file within the
    /// size cap). Possibly transient (hub #6933: the operator's CLI replacing
    /// it), so it never removes a copy by itself: the seed leaves the copy as
    /// it is and the sweep counts a failed pass.
    Missing,
    /// A credentials file without `claudeAiOauth` (no Claude account login):
    /// the seed copies nothing and removes a stale copy.
    Absent,
    /// The access-only copy and its token's `expiresAt` (Unix ms).
    Access { bytes: Vec<u8>, expires_at_ms: i64 },
}

/// The access-only form of the operator's `.credentials.json` (hub #6921):
/// a `claudeAiOauth` object with only the [`LOGIN_KEPT`] fields. Never
/// includes a credential value in an error.
///
/// # Errors
/// The file is not JSON, or its `claudeAiOauth` has no access token or no
/// integer `expiresAt`.
pub(crate) fn access_only(master: Option<&[u8]>) -> Result<Login, String> {
    let Some(bytes) = master else {
        return Ok(Login::Missing);
    };
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| "the operator's Claude .credentials.json is not JSON".to_string())?;
    let Some(oauth) = value.get("claudeAiOauth") else {
        return Ok(Login::Absent);
    };
    let has_token = oauth
        .get("accessToken")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|token| !token.is_empty());
    let expires_at_ms = oauth.get("expiresAt").and_then(serde_json::Value::as_i64);
    let (true, Some(expires_at_ms)) = (has_token, expires_at_ms) else {
        return Err(
            "the operator's Claude login has no access token with an expiresAt to copy".into(),
        );
    };
    let mut kept = serde_json::Map::new();
    for key in LOGIN_KEPT {
        if let Some(field) = oauth.get(*key) {
            kept.insert((*key).to_string(), field.clone());
        }
    }
    let mut copy = serde_json::Map::new();
    copy.insert("claudeAiOauth".into(), serde_json::Value::Object(kept));
    let bytes = serde_json::to_vec(&serde_json::Value::Object(copy))
        .map_err(|error| format!("cannot encode the login copy: {error}"))?;
    Ok(Login::Access {
        bytes,
        expires_at_ms,
    })
}

/// `Ok` when a token expiring at `expires_at_ms` has at least `min` left at
/// `now_ms`; otherwise the refusal detail.
pub(crate) fn require_remaining(
    expires_at_ms: i64,
    now_ms: i64,
    min: Duration,
) -> Result<(), String> {
    let remaining_ms = expires_at_ms.saturating_sub(now_ms);
    let min_ms = i64::try_from(min.as_millis()).unwrap_or(i64::MAX);
    if remaining_ms >= min_ms {
        return Ok(());
    }
    let state = if remaining_ms <= 0 {
        "has expired".to_string()
    } else {
        format!("expires in {}s", remaining_ms / 1000)
    };
    Err(format!(
        "the operator's Claude access token {state}, under the {}s a fenced launch needs; a fenced sandbox holds no refresh token, so refresh the operator's login on the host (run claude there) and relaunch",
        min.as_secs()
    ))
}

/// Unix time in milliseconds.
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Claude's project key of a working directory: every character that is not
/// an ASCII letter or digit becomes `-`.
pub(super) fn project_key(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The sandbox root and the two names below it of a config dir
/// `<root>/<scratch>/<config>`.
pub(crate) fn split_config_dir(dir: &Path) -> Result<(&Path, &str, &str), String> {
    fn name(path: &Path) -> Result<&str, String> {
        path.file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{} has no usable name", path.display()))
    }
    let scratch = dir
        .parent()
        .ok_or_else(|| format!("{} has no parent", dir.display()))?;
    let root = scratch
        .parent()
        .ok_or_else(|| format!("{} has no parent", scratch.display()))?;
    Ok((root, name(scratch)?, name(dir)?))
}

/// Seed `dir` from `master` at `now_ms`. `working_dir` and `resume` select
/// the one transcript copied for a resumed conversation. `account_route` is
/// true when the launch authenticates with the operator's account login (no
/// [`NON_ACCOUNT_ROUTE_ENV`] route).
///
/// # Errors
/// [`SeedError::Login`] when the operator's login cannot be copied for a
/// fenced launch, [`SeedError::Prepare`] naming what could not be prepared;
/// the caller refuses the launch with it.
pub(crate) fn seed_for_launch(
    master: &Master,
    dir: &Path,
    working_dir: Option<&Path>,
    resume: Option<&str>,
    now_ms: i64,
    account_route: bool,
) -> Result<(), SeedError> {
    if master.dir == dir {
        return Err(SeedError::Prepare(
            "the daemon's CLAUDE_CONFIG_DIR is this sandbox's own config dir".into(),
        ));
    }
    // The login is judged before the sandbox is touched.
    let (login, note) = super::claude_keychain::login(master);
    // hub #9781: a refusal also says why the Keychain item did not help.
    let refused = |detail: String| {
        SeedError::Login(match &note {
            Some(note) => format!("{detail}; {note}"),
            None => detail,
        })
    };
    let mut login = login.map_err(refused)?;
    // hub #7017: a launch that needs the operator's account login while its
    // credentials file is missing.
    let needs_missing_account =
        account_route && login == Login::Missing && master.names_account_login();
    if needs_missing_account {
        std::thread::sleep(MISSING_LOGIN_REREAD_PAUSE);
        login = master.login().map_err(refused)?;
    }
    match &login {
        Login::Access { expires_at_ms, .. } => {
            require_remaining(*expires_at_ms, now_ms, LOGIN_MIN_REMAINING).map_err(refused)?;
        }
        // Still missing: only a login copy this sandbox already holds, with
        // the launch floor left, can carry the turn (hub #6933 keeps it).
        Login::Missing if needs_missing_account => {
            let (root, scratch, name) = split_config_dir(dir).map_err(SeedError::Prepare)?;
            let held = fs::open_existing(root, &[scratch, name])
                .map_err(SeedError::Prepare)?
                .map(|config| config.read(CREDENTIALS, MAX_CONFIG_BYTES))
                .transpose()
                .map_err(SeedError::Prepare)?
                .flatten();
            // #7714: the held copy is placed again in its access-only form.
            match held.as_deref().map(|held| access_only(Some(held))) {
                Some(Ok(
                    held @ Login::Access {
                        expires_at_ms: held_expiry,
                        ..
                    },
                )) if require_remaining(held_expiry, now_ms, LOGIN_MIN_REMAINING).is_ok() => {
                    login = held;
                }
                _ => {
                    return Err(refused(format!(
                        "the operator's Claude credentials file is missing while its .claude.json names a Claude account login, and this sandbox holds no login copy with the {}s a fenced launch needs; a fenced sandbox holds no refresh token, so restore the operator's login on the host (run claude there) and relaunch",
                        LOGIN_MIN_REMAINING.as_secs()
                    )));
                }
            }
        }
        Login::Missing | Login::Absent => {}
    }
    let (root, scratch, name) = split_config_dir(dir).map_err(SeedError::Prepare)?;
    let config = fs::open_config_dir(root, scratch, name).map_err(SeedError::Prepare)?;
    seed_into(master, &config, &login, working_dir, resume, root).map_err(SeedError::Prepare)
}

fn seed_into(
    master: &Master,
    config: &fs::Dir,
    login: &Login,
    working_dir: Option<&Path>,
    resume: Option<&str>,
    root: &Path,
) -> Result<(), String> {
    {
        let _guard = login_copy_lock();
        match login {
            Login::Access {
                bytes,
                expires_at_ms,
            } => {
                // hub #6933: never replaces a copy holding a later token.
                place_login(config, bytes, *expires_at_ms)?;
                if !config.exists(SEEDED_MARKER)? {
                    config.write(SEEDED_MARKER, b"")?;
                }
            }
            Login::Absent => {
                config.remove(CREDENTIALS)?;
                config.remove(SEEDED_MARKER)?;
            }
            // hub #6933: a missing file may be the operator's CLI replacing
            // it; the copy stays and the sweep judges consecutive passes.
            Login::Missing => {}
        }
        note_seeded(root);
    }

    if let Some(bytes) = read_capped(&master.dir.join(SETTINGS), MAX_CONFIG_BYTES)? {
        if let Ok(serde_json::Value::Object(mut settings)) =
            serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            for key in SETTINGS_DROPPED {
                settings.remove(*key);
            }
            let text = serde_json::to_vec_pretty(&serde_json::Value::Object(settings))
                .map_err(|error| format!("settings.json: {error}"))?;
            config.write(SETTINGS, &text)?;
        }
    }

    if !config.exists(STATE)? {
        let mut state = serde_json::Map::new();
        if let Some(bytes) = read_capped(&master.state_file, MAX_CONFIG_BYTES)?
            && let Ok(serde_json::Value::Object(operator)) =
                serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            for key in STATE_KEYS {
                if let Some(value) = operator.get(*key) {
                    state.insert((*key).to_string(), value.clone());
                }
            }
        }
        state
            .entry("hasCompletedOnboarding")
            .or_insert(serde_json::Value::Bool(true));
        let text = serde_json::to_vec_pretty(&serde_json::Value::Object(state))
            .map_err(|error| format!(".claude.json: {error}"))?;
        config.write(STATE, &text)?;
    }

    if let (Some(cwd), Some(id)) = (working_dir, resume) {
        copy_transcript(master, config, cwd, root, id)?;
    }
    Ok(())
}

fn copy_transcript(
    master: &Master,
    config: &fs::Dir,
    cwd: &Path,
    root: &Path,
    id: &str,
) -> Result<(), String> {
    // A conversation id names one file; anything else is not copied.
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Ok(());
    }
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let key = project_key(&cwd);
    let name = format!("{id}.jsonl");
    let source = master.dir.join(PROJECTS).join(&key).join(&name);
    if !source.is_file() {
        return Ok(());
    }
    // Each level is opened relative to its parent, never through a symlink.
    let projects = config.ensure_dir(PROJECTS)?;
    let destination = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let target = projects.ensure_dir(&project_key(&destination))?;
    if target.exists(&name)? {
        return Ok(());
    }
    let Some(bytes) = read_capped(&source, MAX_TRANSCRIPT_BYTES)? else {
        return Ok(());
    };
    target.write(&name, &bytes)
}

/// Serializes every write or removal of a login copy (the seed and the
/// sweep), so a sweep never removes a copy a launch is writing.
static LOGIN_COPY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Sandbox roots seeded recently: the sweep leaves their copy alone for
/// [`SEED_GRACE`] while the launch's session row catches up.
static SEEDED: std::sync::Mutex<Vec<(PathBuf, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());
/// How long a fresh seed is kept from the terminal-session removal.
pub(crate) const SEED_GRACE: Duration = Duration::from_secs(300);

pub(crate) fn login_copy_lock() -> std::sync::MutexGuard<'static, ()> {
    LOGIN_COPY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn note_seeded(root: &Path) {
    let mut seeded = SEEDED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    seeded.retain(|(path, at)| path != root && at.elapsed() < SEED_GRACE);
    seeded.push((root.to_path_buf(), std::time::Instant::now()));
}

/// True when `root` was seeded within [`SEED_GRACE`].
pub(crate) fn seeded_recently(root: &Path) -> bool {
    SEEDED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|(path, at)| path == root && at.elapsed() < SEED_GRACE)
}

/// The `claudeAiOauth.expiresAt` (Unix ms) of a login copy's bytes, `None`
/// when they hold none. Reads no other field.
pub(crate) fn copy_expires_at(bytes: &[u8]) -> Option<i64> {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get("claudeAiOauth")?
        .get("expiresAt")?
        .as_i64()
}

/// What [`place_login`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placed {
    /// The copy already held these bytes.
    Unchanged,
    /// The copy holds a token with a later `expiresAt`; kept (hub #6933).
    KeptNewer,
    /// The copy was written.
    Written,
}

/// Write the access-only login `bytes` (token expiring at `expires_at_ms`)
/// into `config` unless the copy there already holds them or holds a token
/// with a later `expiresAt` (hub #6933: a sweep or seed that read the
/// operator's login before a refresh never writes it over the refreshed
/// copy another writer placed first). Called under [`login_copy_lock`].
fn place_login(config: &fs::Dir, bytes: &[u8], expires_at_ms: i64) -> Result<Placed, String> {
    let placed = match config.read(CREDENTIALS, MAX_CONFIG_BYTES)? {
        Some(current) if current == bytes => Placed::Unchanged,
        Some(current)
            if copy_expires_at(&current).is_some_and(|held| held > expires_at_ms)
                && is_access_only(&current) =>
        {
            Placed::KeptNewer
        }
        _ => Placed::Written,
    };
    // Written anew even when unchanged, which also makes the copy private
    // without opening a name already there.
    if placed != Placed::KeptNewer {
        config.write(CREDENTIALS, bytes)?;
    }
    Ok(placed)
}

fn is_access_only(held: &[u8]) -> bool {
    matches!(access_only(Some(held)), Ok(Login::Access { bytes, .. }) if bytes == held)
}

/// Remove the login copy of the sandbox at `root` and its seed marker,
/// through descriptors (its sessions are terminal or the mode left
/// `enforce`). `Ok(false)` when there is no copy (no scratch, no config dir,
/// no file). Serialized with [`seed_for_launch`] and the login-copy sweep via
/// [`login_copy_lock`].
///
/// # Errors
/// A planted symlink where a directory belongs, or an I/O error.
pub fn remove_login(root: &Path) -> Result<bool, String> {
    let _guard = login_copy_lock();
    remove_login_locked(root)
}

/// Check both names independently. A daemon can die between their writes.
/// This probe never creates a directory or reads the login.
///
/// # Errors
/// A symlink in place of a directory, or an I/O error.
pub fn session_login_present(base: &Path, id: uuid::Uuid) -> Result<bool, String> {
    let _guard = login_copy_lock();
    let Some(config) = fs::open_existing(base, &[&id.to_string(), SCRATCH_NAME, DIR_NAME])? else {
        return Ok(false);
    };
    Ok(config.exists(CREDENTIALS)? || config.exists(SEEDED_MARKER)?)
}

/// Pin the trusted base before opening this session's UUID directory.
///
/// # Errors
/// A symlink in place of a directory, or an I/O error.
pub fn remove_session_login(base: &Path, id: uuid::Uuid) -> Result<bool, String> {
    let _guard = login_copy_lock();
    remove_login_from(fs::open_existing(
        base,
        &[&id.to_string(), SCRATCH_NAME, DIR_NAME],
    )?)
}

/// [`remove_login`] for callers that already hold [`login_copy_lock`].
pub(crate) fn remove_login_locked(root: &Path) -> Result<bool, String> {
    remove_login_from(fs::open_existing(root, &[SCRATCH_NAME, DIR_NAME])?)
}

fn remove_login_from(config: Option<fs::Dir>) -> Result<bool, String> {
    let Some(config) = config else {
        return Ok(false);
    };
    let removed = config.remove(CREDENTIALS)?;
    config.remove(SEEDED_MARKER)?;
    Ok(removed)
}

/// Withdraw the login copy of the live sandbox at `root` while the
/// operator's login is unusable (hub #6933): the copy goes, the seed marker
/// stays, so [`refresh_login`] recreates it once the operator's login is
/// usable again. `Ok(false)` when there is no copy.
///
/// # Errors
/// A planted symlink where a directory belongs, or an I/O error.
pub(crate) fn withdraw_login(root: &Path) -> Result<bool, String> {
    let Some(config) = fs::open_existing(root, &[SCRATCH_NAME, DIR_NAME])? else {
        return Ok(false);
    };
    config.remove(CREDENTIALS)
}

/// #7714: `Ok(false)` when the copy must be withdrawn; a held copy is re-stripped and made private.
///
/// # Errors
/// A planted symlink where a directory belongs, or an I/O error.
pub(crate) fn hold_copy(root: &Path, now_ms: i64) -> Result<bool, String> {
    let Some(config) = fs::open_existing(root, &[SCRATCH_NAME, DIR_NAME])? else {
        return Ok(true);
    };
    let Some(held) = config.read(CREDENTIALS, MAX_CONFIG_BYTES)? else {
        return Ok(!config.exists(CREDENTIALS)?);
    };
    let Ok(Login::Access {
        bytes,
        expires_at_ms,
    }) = access_only(Some(&held))
    else {
        return Ok(false);
    };
    if expires_at_ms <= now_ms {
        return Ok(false);
    }
    config.restrict_dir()?;
    if bytes != held {
        config.write(CREDENTIALS, &bytes)?;
    }
    config.restrict_file(CREDENTIALS)?;
    Ok(true)
}

/// What [`refresh_login`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refreshed {
    /// No copy and no seed marker (or no config dir): nothing to keep current.
    NotSeeded,
    /// The copy already held these bytes.
    Unchanged,
    /// The copy holds a token with a later `expiresAt`; kept (hub #6933).
    KeptNewer,
    /// The copy was replaced.
    Replaced,
    /// The copy was missing in a dir the seed marked, and was written again
    /// (hub #6933: a withdrawn copy heals without a relaunch).
    Recreated,
}

/// Keep the login copy of the sandbox at `root` current with `bytes` (the
/// operator's access-only login, expiring at `expires_at_ms`): replace a
/// copy holding an older token, and recreate a missing copy where the seed
/// left its marker (the sandbox was seeded under `enforce`). Never creates a
/// copy in a dir the seed did not mark. Called under [`login_copy_lock`].
///
/// # Errors
/// A planted symlink where a directory belongs, or an I/O error.
pub(crate) fn refresh_login(
    root: &Path,
    bytes: &[u8],
    expires_at_ms: i64,
) -> Result<Refreshed, String> {
    let Some(config) = fs::open_existing(root, &[SCRATCH_NAME, DIR_NAME])? else {
        return Ok(Refreshed::NotSeeded);
    };
    config.restrict_dir()?;
    if !config.exists(CREDENTIALS)? {
        if !config.exists(SEEDED_MARKER)? {
            return Ok(Refreshed::NotSeeded);
        }
        config.write(CREDENTIALS, bytes)?;
        return Ok(Refreshed::Recreated);
    }
    Ok(match place_login(&config, bytes, expires_at_ms)? {
        Placed::Unchanged => Refreshed::Unchanged,
        Placed::KeptNewer => Refreshed::KeptNewer,
        Placed::Written => Refreshed::Replaced,
    })
}

/// The file's bytes, `None` when it does not exist or is larger than `cap`.
/// Reads the operator's own config by path (no worker can write it).
pub(crate) fn read_capped(path: &Path, cap: u64) -> Result<Option<Vec<u8>>, String> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= cap => std::fs::read(path)
            .map(Some)
            .map_err(|error| format!("read {}: {error}", path.display())),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Descriptor-bound access to the sandbox-side dirs (hub #6921 item 3).
#[cfg(unix)]
pub(crate) mod fs {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat, renameat};
    use nix::sys::stat::{Mode, fchmod, mkdirat};
    use nix::unistd::{UnlinkatFlags, unlinkat};
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::Path;

    /// An open directory and the path it was reached by (for messages).
    pub(crate) struct Dir {
        fd: OwnedFd,
        label: String,
    }

    fn dir_flags() -> OFlag {
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
    }

    fn describe(label: &str, error: Errno) -> String {
        match error {
            Errno::ELOOP | Errno::ENOTDIR => {
                format!("{label} is not a directory (a symlink or file was planted there)")
            }
            other => format!("{label}: {}", other.desc()),
        }
    }

    impl Dir {
        pub(crate) fn link_codex_sessions(&self, target: &Path) -> Result<(), String> {
            self.link("sessions", target, false)
        }

        // #9505: an empty directory gives way to the link and one with entries is kept beside it; a file does only with `replace_file`.
        pub(crate) fn link(
            &self,
            name: &str,
            target: &Path,
            replace_file: bool,
        ) -> Result<(), String> {
            use nix::fcntl::readlinkat;
            use nix::unistd::symlinkat;

            let fd = self.fd.as_fd();
            match readlinkat(fd, name) {
                Ok(current) if Path::new(&current) == target => return Ok(()),
                Ok(_) => {
                    unlinkat(fd, name, UnlinkatFlags::NoRemoveDir).map_err(|err| err.to_string())?
                }
                Err(Errno::ENOENT) => {}
                Err(Errno::EINVAL) => {
                    let file_removed =
                        replace_file && unlinkat(fd, name, UnlinkatFlags::NoRemoveDir).is_ok();
                    if !file_removed && self.open_dir(name)?.is_some() {
                        match unlinkat(fd, name, UnlinkatFlags::RemoveDir) {
                            Ok(()) => {}
                            Err(Errno::ENOTEMPTY | Errno::EEXIST) => {
                                let legacy = format!("{name}.seed-legacy-{}", uuid::Uuid::new_v4());
                                renameat(fd, name, fd, legacy.as_str())
                                    .map_err(|err| err.to_string())?;
                            }
                            Err(err) => return Err(err.to_string()),
                        }
                    }
                }
                Err(err) => return Err(err.to_string()),
            }
            symlinkat(target, fd, name).map_err(|err| err.to_string())
        }

        fn child_label(&self, name: &str) -> String {
            format!("{}/{name}", self.label)
        }

        fn open_dir(&self, name: &str) -> Result<Option<Dir>, String> {
            match openat(&self.fd, name, dir_flags(), Mode::empty()) {
                Ok(fd) => Ok(Some(Dir {
                    fd,
                    label: self.child_label(name),
                })),
                Err(Errno::ENOENT) => Ok(None),
                Err(error) => Err(describe(&self.child_label(name), error)),
            }
        }

        /// Create `name` (mode 0700) or accept an existing real directory;
        /// refuse a symlink or file.
        pub(crate) fn ensure_dir(&self, name: &str) -> Result<Dir, String> {
            let label = self.child_label(name);
            match mkdirat(&self.fd, name, Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(error) => return Err(format!("create {label}: {}", error.desc())),
            }
            let dir = self
                .open_dir(name)?
                .ok_or_else(|| format!("{label} vanished while it was prepared"))?;
            fchmod(dir.fd.as_fd(), Mode::S_IRWXU)
                .map_err(|error| format!("chmod {label}: {}", error.desc()))?;
            Ok(dir)
        }

        /// True when `name` exists (as anything, a symlink included).
        pub(crate) fn exists(&self, name: &str) -> Result<bool, String> {
            let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
            match openat(&self.fd, name, flags, Mode::empty()) {
                Ok(fd) => {
                    drop(fd);
                    Ok(true)
                }
                Err(Errno::ENOENT) => Ok(false),
                Err(_) => Ok(true),
            }
        }

        pub(crate) fn open_regular(
            &self,
            name: &str,
        ) -> Result<Option<(std::fs::File, u64)>, String> {
            let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
            let fd = match openat(&self.fd, name, flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::ENOENT | Errno::ELOOP | Errno::ENXIO) => return Ok(None),
                Err(error) => return Err(describe(&self.child_label(name), error)),
            };
            let file = std::fs::File::from(fd);
            let meta = file
                .metadata()
                .map_err(|error| format!("{}: {error}", self.child_label(name)))?;
            Ok(meta.is_file().then_some((file, meta.len())))
        }

        /// The bytes of the regular file `name`, `None` when it is missing,
        /// not a regular file (a symlink included) or larger than `cap`.
        pub(crate) fn read(&self, name: &str, cap: u64) -> Result<Option<Vec<u8>>, String> {
            let Some((mut file, len)) = self.open_regular(name)? else {
                return Ok(None);
            };
            if len > cap {
                return Ok(None);
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|error| format!("read {}: {error}", self.child_label(name)))?;
            Ok(Some(bytes))
        }

        /// Write `name` through a fresh exclusive temp file (mode 0600)
        /// renamed into place in this directory: never through a symlink
        /// planted at either name.
        pub(crate) fn write(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let temp = format!(".{name}.rsi-seed-{}-{nanos}", std::process::id());
            let dirfd = self.fd.as_fd();
            let flags = OFlag::O_WRONLY
                | OFlag::O_CREAT
                | OFlag::O_EXCL
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC;
            let result = openat(dirfd, temp.as_str(), flags, Mode::S_IRUSR | Mode::S_IWUSR)
                .map_err(|error| error.desc().to_string())
                .and_then(|fd| {
                    std::fs::File::from(fd)
                        .write_all(bytes)
                        .map_err(|error| error.to_string())
                })
                .and_then(|()| {
                    renameat(dirfd, temp.as_str(), dirfd, name)
                        .map_err(|error| error.desc().to_string())
                });
            if let Err(error) = result {
                let _ = unlinkat(dirfd, temp.as_str(), UnlinkatFlags::NoRemoveDir);
                return Err(format!("write {}: {error}", self.child_label(name)));
            }
            Ok(())
        }

        pub(crate) fn restrict_file(&self, name: &str) -> Result<(), String> {
            let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
            let fd = match openat(&self.fd, name, flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::ENOENT) => return Ok(()),
                Err(error) => return Err(describe(&self.child_label(name), error)),
            };
            fchmod(fd.as_fd(), Mode::S_IRUSR | Mode::S_IWUSR)
                .map_err(|error| format!("chmod {}: {}", self.child_label(name), error.desc()))
        }

        pub(crate) fn restrict_dir(&self) -> Result<(), String> {
            fchmod(self.fd.as_fd(), Mode::S_IRWXU)
                .map_err(|error| format!("chmod {}: {}", self.label, error.desc()))
        }

        pub(crate) fn rename(&self, from: &str, to: &str) -> Result<(), String> {
            renameat(&self.fd, from, &self.fd, to)
                .map_err(|error| format!("rename {}: {}", self.child_label(from), error.desc()))
        }

        /// Unlink `name` (never what a symlink there points at). `Ok(true)`
        /// when something was removed.
        pub(crate) fn remove(&self, name: &str) -> Result<bool, String> {
            match unlinkat(&self.fd, name, UnlinkatFlags::NoRemoveDir) {
                Ok(()) => Ok(true),
                Err(Errno::ENOENT) => Ok(false),
                Err(error) => Err(format!(
                    "remove {}: {}",
                    self.child_label(name),
                    error.desc()
                )),
            }
        }
    }

    fn open_root(root: &Path) -> Result<Option<Dir>, String> {
        let label = root.display().to_string();
        match open(root, dir_flags(), Mode::empty()) {
            Ok(fd) => Ok(Some(Dir { fd, label })),
            Err(Errno::ENOENT) => Ok(None),
            Err(error) => Err(describe(&label, error)),
        }
    }

    /// Open `root`, then each existing directory in `names` below it, then
    /// `create` (made 0700 when missing), all without following a symlink.
    pub(crate) fn open_chain(
        root: &Path,
        names: &[&str],
        create: Option<&str>,
    ) -> Result<Dir, String> {
        let mut dir =
            open_root(root)?.ok_or_else(|| format!("{}: no such directory", root.display()))?;
        for name in names {
            let label = dir.child_label(name);
            dir = dir
                .open_dir(name)?
                .ok_or_else(|| format!("{label}: no such directory"))?;
        }
        match create {
            Some(name) => dir.ensure_dir(name),
            None => Ok(dir),
        }
    }

    // #1630: macOS keeps TMPDIR external (#8750), so create <sandbox>/.rsi-tmp with O_NOFOLLOW when absent before opening the provider config dir.
    pub(crate) fn open_config_dir(root: &Path, scratch: &str, name: &str) -> Result<Dir, String> {
        #[cfg(target_os = "macos")]
        {
            let dir =
                open_root(root)?.ok_or_else(|| format!("{}: no such directory", root.display()))?;
            dir.ensure_dir(scratch)?.ensure_dir(name)
        }
        #[cfg(not(target_os = "macos"))]
        {
            open_chain(root, &[scratch], Some(name))
        }
    }

    /// Open `root` and every directory in `names` below it without following
    /// a symlink; `None` when one of them does not exist.
    pub(crate) fn open_existing(root: &Path, names: &[&str]) -> Result<Option<Dir>, String> {
        let Some(mut dir) = open_root(root)? else {
            return Ok(None);
        };
        for name in names {
            match dir.open_dir(name)? {
                Some(next) => dir = next,
                None => return Ok(None),
            }
        }
        Ok(Some(dir))
    }
}

/// No descriptor-relative file API off Unix: every sandbox-side step fails
/// with a typed unsupported reason (`enforce` is refused there before any
/// seed runs).
#[cfg(not(unix))]
pub(crate) mod fs {
    use std::path::Path;

    const UNSUPPORTED: &str =
        "the per-sandbox Claude config dir needs descriptor-relative file access (Unix only)";

    pub(crate) struct Dir;

    impl Dir {
        pub(crate) fn link_codex_sessions(&self, _: &Path) -> Result<(), String> {
            Err(UNSUPPORTED.into())
        }

        pub(crate) fn link(&self, _: &str, _: &Path, _: bool) -> Result<(), String> {
            Err(UNSUPPORTED.into())
        }

        pub(crate) fn ensure_dir(&self, _: &str) -> Result<Dir, String> {
            Err(UNSUPPORTED.into())
        }
        pub(crate) fn exists(&self, _: &str) -> Result<bool, String> {
            Err(UNSUPPORTED.into())
        }
        pub(crate) fn read(&self, _: &str, _: u64) -> Result<Option<Vec<u8>>, String> {
            Err(UNSUPPORTED.into())
        }
        pub(crate) fn write(&self, _: &str, _: &[u8]) -> Result<(), String> {
            Err(UNSUPPORTED.into())
        }
        pub(crate) fn rename(&self, _: &str, _: &str) -> Result<(), String> {
            Err(UNSUPPORTED.into())
        }
        pub(crate) fn remove(&self, _: &str) -> Result<bool, String> {
            Err(UNSUPPORTED.into())
        }
        pub(crate) fn restrict_file(&self, _: &str) -> Result<(), String> {
            Err(UNSUPPORTED.into())
        }
        pub(crate) fn restrict_dir(&self) -> Result<(), String> {
            Err(UNSUPPORTED.into())
        }
    }

    pub(crate) fn open_chain(_: &Path, _: &[&str], _: Option<&str>) -> Result<Dir, String> {
        Err(UNSUPPORTED.into())
    }

    pub(crate) fn open_config_dir(_: &Path, _: &str, _: &str) -> Result<Dir, String> {
        Err(UNSUPPORTED.into())
    }

    pub(crate) fn open_existing(_: &Path, _: &[&str]) -> Result<Option<Dir>, String> {
        Ok(None)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// [`seed_for_launch`] for a launch on the operator's account login.
    fn seed(
        master: &Master,
        dir: &Path,
        working_dir: Option<&Path>,
        resume: Option<&str>,
        now_ms: i64,
    ) -> Result<(), SeedError> {
        seed_for_launch(master, dir, working_dir, resume, now_ms, true)
    }

    /// A synthetic token lifetime far beyond [`LOGIN_MIN_REMAINING`] at
    /// `NOW`.
    const NOW: i64 = 1_000_000;
    const LATER: i64 = NOW + 8 * 3600 * 1000;

    struct Fixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        sandbox: PathBuf,
        config: PathBuf,
    }

    fn login(access: &str, expires: i64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"synthetic-refresh","refreshTokenExpiresAt":9,"expiresAt":{expires},"scopes":["user:inference"],"subscriptionType":"max","rateLimitTier":"t","futureSecret":"x"}},"mcpOAuth":{{"srv":{{"accessToken":"m"}}}}}}"#
        )
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let sandbox = root.join("sandboxes/aaaa");
        std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
        std::fs::create_dir_all(sandbox.join(SCRATCH_NAME)).unwrap();
        std::fs::write(home.join(".claude/.credentials.json"), login("a1", LATER)).unwrap();
        std::fs::write(
            home.join(".claude/settings.json"),
            r#"{"env":{"A":"1"},"hooks":{"Stop":[]},"statusLine":{"command":"x"},"model":"opus"}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".claude.json"),
            r#"{"userID":"u","oauthAccount":{"accountUuid":"acc"},"projects":{"/other":{"history":["secret prompt"]}},"hasCompletedOnboarding":true}"#,
        )
        .unwrap();
        Fixture {
            config: sandbox.join(SCRATCH_NAME).join(DIR_NAME),
            _dir: dir,
            home,
            sandbox,
        }
    }

    fn json(path: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn keys(value: &serde_json::Value) -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    /// The seed writes an access-only login (hub #6921: no refresh token,
    /// no field outside [`LOGIN_KEPT`]), the settings minus hook commands
    /// and a minimal state without the operator's history, and never
    /// touches the operator's files.
    #[test]
    fn seed_copies_an_access_only_login_and_settings_and_keeps_history_out() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        let before = std::fs::read(fx.home.join(".claude.json")).unwrap();
        let login_before = std::fs::read(fx.home.join(".claude/.credentials.json")).unwrap();
        seed(&master, &fx.config, Some(&fx.sandbox), None, NOW).unwrap();
        let copy = json(&fx.config.join(CREDENTIALS));
        assert_eq!(keys(&copy), ["claudeAiOauth"]);
        assert_eq!(
            keys(&copy["claudeAiOauth"]),
            [
                "accessToken",
                "expiresAt",
                "rateLimitTier",
                "scopes",
                "subscriptionType"
            ]
        );
        assert_eq!(copy["claudeAiOauth"]["accessToken"], "a1");
        assert_eq!(copy["claudeAiOauth"]["expiresAt"], LATER);
        let settings = json(&fx.config.join(SETTINGS));
        assert_eq!(settings["model"], "opus");
        assert_eq!(settings["env"]["A"], "1");
        assert_eq!(keys(&settings), ["env", "model"]);
        let state = json(&fx.config.join(STATE));
        assert_eq!(state["userID"], "u");
        assert_eq!(state["oauthAccount"]["accountUuid"], "acc");
        assert_eq!(state["hasCompletedOnboarding"], true);
        assert_eq!(
            keys(&state),
            ["hasCompletedOnboarding", "oauthAccount", "userID"]
        );
        assert_eq!(std::fs::read(fx.home.join(".claude.json")).unwrap(), before);
        assert_eq!(
            std::fs::read(fx.home.join(".claude/.credentials.json")).unwrap(),
            login_before
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&fx.config).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let mode = std::fs::metadata(fx.config.join(CREDENTIALS))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    /// The copy always follows the operator's login (a sandbox cannot
    /// refresh, so the operator's is the newest); the state file is
    /// written once.
    #[test]
    fn the_copy_follows_the_operator_login_and_the_state_is_kept() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        std::fs::write(
            fx.config.join(CREDENTIALS),
            login("planted-by-worker", LATER - 1),
        )
        .unwrap();
        std::fs::write(fx.config.join(STATE), r#"{"numStartups":7}"#).unwrap();
        seed(&master, &fx.config, None, None, NOW).unwrap();
        let copy = json(&fx.config.join(CREDENTIALS));
        assert_eq!(copy["claudeAiOauth"]["accessToken"], "a1");
        assert_eq!(keys(&copy["claudeAiOauth"]).len(), 5);
        assert_eq!(json(&fx.config.join(STATE))["numStartups"], 7);
        std::fs::write(
            fx.home.join(".claude/.credentials.json"),
            login("op2", LATER + 5),
        )
        .unwrap();
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert_eq!(
            json(&fx.config.join(CREDENTIALS))["claudeAiOauth"]["accessToken"],
            "op2"
        );
    }

    /// An operator token with less than [`LOGIN_MIN_REMAINING`] left, or no
    /// usable token, refuses the launch with the login reason before the
    /// sandbox is touched.
    #[test]
    fn an_expiring_or_unusable_login_refuses_the_seed() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        let min_ms = i64::try_from(LOGIN_MIN_REMAINING.as_millis()).unwrap();
        std::fs::write(
            fx.home.join(".claude/.credentials.json"),
            login("a1", NOW + min_ms - 1),
        )
        .unwrap();
        let error = seed(&master, &fx.config, None, None, NOW).unwrap_err();
        let SeedError::Login(detail) = error else {
            panic!("expected a login refusal, got {error:?}");
        };
        assert!(detail.contains("expires in 359s"), "{detail}");
        assert!(!fx.config.exists());
        std::fs::write(
            fx.home.join(".claude/.credentials.json"),
            login("a1", NOW - 1),
        )
        .unwrap();
        let SeedError::Login(detail) = seed(&master, &fx.config, None, None, NOW).unwrap_err()
        else {
            panic!("expected a login refusal");
        };
        assert!(detail.contains("has expired"), "{detail}");
        std::fs::write(
            fx.home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"expiresAt":99999999999}}"#,
        )
        .unwrap();
        assert!(matches!(
            seed(&master, &fx.config, None, None, NOW),
            Err(SeedError::Login(_))
        ));
        std::fs::write(fx.home.join(".claude/.credentials.json"), "not json").unwrap();
        assert!(matches!(
            seed(&master, &fx.config, None, None, NOW),
            Err(SeedError::Login(_))
        ));
        // Exactly the minimum is enough.
        std::fs::write(
            fx.home.join(".claude/.credentials.json"),
            login("a1", NOW + min_ms),
        )
        .unwrap();
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert_eq!(
            json(&fx.config.join(CREDENTIALS))["claudeAiOauth"]["accessToken"],
            "a1"
        );
    }

    /// Hub #6928: the launch floor is six minutes, above the daemon's
    /// refresh trigger, so a turn launched at the floor is still running
    /// when the refresh lands. A launch with seven minutes left is seeded;
    /// one with five minutes left is refused with the login reason before the
    /// sandbox is touched.
    #[test]
    fn the_launch_floor_is_six_minutes() {
        assert_eq!(LOGIN_MIN_REMAINING, Duration::from_secs(360));
        assert!(LOGIN_MIN_REMAINING > super::super::login_refresh::REFRESH_TRIGGER);
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        std::fs::write(
            fx.home.join(".claude/.credentials.json"),
            login("five", NOW + 5 * 60 * 1000),
        )
        .unwrap();
        let error = seed(&master, &fx.config, None, None, NOW).unwrap_err();
        let SeedError::Login(detail) = error else {
            panic!("expected a login refusal, got {error:?}");
        };
        assert!(detail.contains("expires in 300s"), "{detail}");
        assert!(!fx.config.exists());
        std::fs::write(
            fx.home.join(".claude/.credentials.json"),
            login("seven", NOW + 7 * 60 * 1000),
        )
        .unwrap();
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert_eq!(
            json(&fx.config.join(CREDENTIALS))["claudeAiOauth"]["accessToken"],
            "seven"
        );
    }

    /// No Claude account login on the host: no copy, and a stale one goes.
    #[test]
    fn no_operator_login_leaves_no_copy() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert!(fx.config.join(CREDENTIALS).is_file());
        std::fs::write(
            fx.home.join(".claude/.credentials.json"),
            r#"{"mcpOAuth":{}}"#,
        )
        .unwrap();
        assert_eq!(master.login().unwrap(), Login::Absent);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert_eq!(
            std::fs::read_dir(&fx.config)
                .unwrap()
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| name.starts_with(".cred"))
                .count(),
            0
        );
        // No credentials file and a state that names no account (an API-key
        // operator; hub #7017 refuses the account-login case instead).
        std::fs::remove_file(fx.home.join(".claude/.credentials.json")).unwrap();
        std::fs::write(fx.home.join(".claude.json"), r#"{"userID":"u"}"#).unwrap();
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert!(fx.config.join(SETTINGS).is_file());
    }

    /// A resumed conversation's transcript is copied once from this
    /// sandbox's project key; a path-like id is ignored.
    #[test]
    fn seed_copies_the_resumed_transcript_only() {
        let fx = fixture();
        let key = project_key(&fx.sandbox);
        let src = fx.home.join(".claude/projects").join(&key);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("abc-123.jsonl"), "{\"t\":1}\n").unwrap();
        std::fs::write(src.join("other.jsonl"), "{\"t\":2}\n").unwrap();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, Some(&fx.sandbox), Some("abc-123"), NOW).unwrap();
        let copied = fx.config.join(PROJECTS).join(&key);
        assert_eq!(
            std::fs::read_to_string(copied.join("abc-123.jsonl")).unwrap(),
            "{\"t\":1}\n"
        );
        assert_eq!(std::fs::read_dir(&copied).unwrap().count(), 1);
        seed(&master, &fx.config, Some(&fx.sandbox), Some("../../x"), NOW).unwrap();
        assert!(key.starts_with('-') && !key.contains('/') && !key.contains('.'));
    }

    fn prepare_error(result: Result<(), SeedError>) -> String {
        match result {
            Err(SeedError::Prepare(detail)) => detail,
            other => panic!("expected a prepare refusal, got {other:?}"),
        }
    }

    /// A symlink planted where the scratch, the config dir or a dir below
    /// it belongs fails the seed and writes nothing through it (hub #6921:
    /// every step is descriptor-relative, so a swap between check and write
    /// cannot redirect the daemon into the operator's `~/.claude`).
    #[test]
    fn a_planted_symlink_fails_the_seed() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        let operator_dir = fx.home.join(".claude");
        let operator_settings = std::fs::read(operator_dir.join(SETTINGS)).unwrap();
        std::os::unix::fs::symlink(&operator_dir, &fx.config).unwrap();
        let error = prepare_error(seed(&master, &fx.config, None, None, NOW));
        assert!(error.contains("not a directory"), "{error}");
        assert_eq!(
            std::fs::read(operator_dir.join(SETTINGS)).unwrap(),
            operator_settings
        );
        std::fs::remove_file(&fx.config).unwrap();

        // The scratch itself swapped for a symlink.
        let scratch = fx.sandbox.join(SCRATCH_NAME);
        std::fs::rename(&scratch, fx.sandbox.join("moved")).unwrap();
        std::os::unix::fs::symlink(&operator_dir, &scratch).unwrap();
        let error = prepare_error(seed(&master, &fx.config, None, None, NOW));
        assert!(error.contains("not a directory"), "{error}");
        assert_eq!(
            std::fs::read_dir(&operator_dir)
                .unwrap()
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| name == DIR_NAME)
                .count(),
            0
        );
        std::fs::remove_file(&scratch).unwrap();
        std::fs::rename(fx.sandbox.join("moved"), &scratch).unwrap();

        seed(&master, &fx.config, None, None, NOW).unwrap();
        std::os::unix::fs::symlink(operator_dir.join(PROJECTS), fx.config.join(PROJECTS)).unwrap();
        let key = project_key(&fx.sandbox);
        let src = operator_dir.join(PROJECTS).join(&key);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("abc.jsonl"), "x\n").unwrap();
        let error = prepare_error(seed(
            &master,
            &fx.config,
            Some(&fx.sandbox),
            Some("abc"),
            NOW,
        ));
        assert!(error.contains("not a directory"), "{error}");
        // A symlinked settings.json is replaced, never written through.
        std::fs::remove_file(fx.config.join(PROJECTS)).unwrap();
        let decoy = fx.sandbox.join("decoy.json");
        std::fs::write(&decoy, "{}").unwrap();
        std::fs::remove_file(fx.config.join(SETTINGS)).unwrap();
        std::os::unix::fs::symlink(&decoy, fx.config.join(SETTINGS)).unwrap();
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert_eq!(std::fs::read_to_string(&decoy).unwrap(), "{}");
        assert!(
            std::fs::symlink_metadata(fx.config.join(SETTINGS))
                .unwrap()
                .file_type()
                .is_file()
        );
    }

    /// Removal and refresh go through the same descriptors: they act on the
    /// sandbox's own copy and never reach through a planted symlink.
    #[test]
    fn remove_and_refresh_never_follow_a_symlink() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        let Login::Access { bytes, .. } = access_only(Some(login("a2", LATER).as_bytes())).unwrap()
        else {
            panic!("access login expected");
        };
        assert_eq!(
            refresh_login(&fx.sandbox, &bytes, LATER).unwrap(),
            Refreshed::Replaced
        );
        assert_eq!(
            refresh_login(&fx.sandbox, &bytes, LATER).unwrap(),
            Refreshed::Unchanged
        );
        assert_eq!(
            json(&fx.config.join(CREDENTIALS))["claudeAiOauth"]["accessToken"],
            "a2"
        );
        assert!(remove_login(&fx.sandbox).unwrap());
        assert!(!remove_login(&fx.sandbox).unwrap());
        // Removal takes the seed marker too: refresh never creates a copy
        // in a dir that is no longer marked as seeded under enforce.
        assert_eq!(
            refresh_login(&fx.sandbox, &bytes, LATER).unwrap(),
            Refreshed::NotSeeded
        );
        assert!(!fx.config.join(CREDENTIALS).exists());
        assert!(fx.config.join(SETTINGS).is_file());

        let operator_login = fx.home.join(".claude").join(CREDENTIALS);
        let operator_bytes = std::fs::read(&operator_login).unwrap();
        std::fs::remove_dir_all(&fx.config).unwrap();
        std::os::unix::fs::symlink(fx.home.join(".claude"), &fx.config).unwrap();
        let error = remove_login(&fx.sandbox).unwrap_err();
        assert!(error.contains("not a directory"), "{error}");
        assert!(refresh_login(&fx.sandbox, &bytes, LATER).is_err());
        assert!(withdraw_login(&fx.sandbox).is_err());
        assert!(hold_copy(&fx.sandbox, NOW).is_err());
        assert_eq!(std::fs::read(&operator_login).unwrap(), operator_bytes);
        // No scratch at all: nothing to remove.
        let bare = fx.sandbox.parent().unwrap().join("bbbb");
        std::fs::create_dir_all(&bare).unwrap();
        assert!(!remove_login(&bare).unwrap());
        assert!(!remove_login(&fx.sandbox.join("missing")).unwrap());
    }

    fn access(access: &str, expires: i64) -> Vec<u8> {
        match access_only(Some(login(access, expires).as_bytes())).unwrap() {
            Login::Access { bytes, .. } => bytes,
            other => panic!("access login expected, got {other:?}"),
        }
    }

    /// Hub #6933 item 2 (invariant 5): a seed or sweep holding an older
    /// operator login never writes it over a copy holding a later token;
    /// an equal or later one replaces it.
    #[test]
    fn an_older_token_never_replaces_a_newer_copy() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        // A writer that read the refreshed login placed it first.
        assert_eq!(
            refresh_login(&fx.sandbox, &access("refreshed", LATER + 3_600_000), LATER).unwrap(),
            Refreshed::Replaced
        );
        // The pass that read before the refresh comes second: kept.
        assert_eq!(
            refresh_login(&fx.sandbox, &access("stale", LATER), LATER).unwrap(),
            Refreshed::KeptNewer
        );
        // So does a seed whose snapshot of the operator's file is older.
        seed(&master, &fx.config, None, None, NOW).unwrap();
        let copy = json(&fx.config.join(CREDENTIALS));
        assert_eq!(copy["claudeAiOauth"]["accessToken"], "refreshed");
        assert_eq!(copy["claudeAiOauth"]["expiresAt"], LATER + 3_600_000);
        // A later token still replaces it.
        assert_eq!(
            refresh_login(
                &fx.sandbox,
                &access("next", LATER + 7_200_000),
                LATER + 7_200_000
            )
            .unwrap(),
            Refreshed::Replaced
        );
        assert_eq!(
            json(&fx.config.join(CREDENTIALS))["claudeAiOauth"]["accessToken"],
            "next"
        );
    }

    /// Hub #6933 item 1: a missing operator file (the CLI replacing it) is
    /// not a logout: the seed leaves the sandbox's copy and its marker.
    #[test]
    fn a_missing_operator_file_leaves_the_copy() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        std::fs::remove_file(fx.home.join(".claude/.credentials.json")).unwrap();
        assert_eq!(master.login().unwrap(), Login::Missing);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert_eq!(
            json(&fx.config.join(CREDENTIALS))["claudeAiOauth"]["accessToken"],
            "a1"
        );
        assert!(fx.config.join(SEEDED_MARKER).is_file());
    }

    /// Hub #7017 item 2: an account-login launch while the operator's
    /// credentials file is missing and the sandbox holds no usable copy is
    /// refused by name (after one re-read), and the sandbox is untouched; a
    /// held copy with the launch floor left still admits it. A launch on
    /// another route, or an operator whose state names no account login, is
    /// admitted as before.
    #[test]
    fn a_missing_operator_file_refuses_an_account_launch_without_a_usable_copy() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        std::fs::remove_file(fx.home.join(".claude/.credentials.json")).unwrap();
        assert!(master.names_account_login());
        let SeedError::Login(detail) =
            seed_for_launch(&master, &fx.config, None, None, NOW, true).unwrap_err()
        else {
            panic!("a missing login is a login refusal");
        };
        assert!(
            detail.starts_with("the operator's Claude credentials file is missing"),
            "{detail}"
        );
        assert!(detail.contains("360s"), "{detail}");
        assert_eq!(
            std::fs::read_dir(fx.sandbox.join(SCRATCH_NAME))
                .unwrap()
                .count(),
            0,
            "the refused seed created nothing"
        );
        // Another route (Bedrock, an API key) does not need the account.
        seed_for_launch(&master, &fx.config, None, None, NOW, false).unwrap();
        assert!(fx.config.join(STATE).is_file());
        // A held copy with less than the floor left does not carry it...
        std::fs::write(fx.config.join(CREDENTIALS), login("old", NOW + 60_000)).unwrap();
        let min_ms = i64::try_from(LOGIN_MIN_REMAINING.as_millis()).unwrap();
        assert!(matches!(
            seed_for_launch(&master, &fx.config, None, None, NOW, true),
            Err(SeedError::Login(_))
        ));
        // #7714: one with the floor left carries it, placed again access-only.
        std::fs::write(fx.config.join(CREDENTIALS), login("held", NOW + min_ms)).unwrap();
        seed_for_launch(&master, &fx.config, None, None, NOW, true).unwrap();
        assert_eq!(
            json(&fx.config.join(CREDENTIALS))["claudeAiOauth"]["accessToken"],
            "held"
        );
        assert_eq!(
            std::fs::read(fx.config.join(CREDENTIALS)).unwrap(),
            access("held", NOW + min_ms)
        );
        // An operator whose state names no account login (an API-key
        // operator): admitted, nothing to copy.
        std::fs::remove_file(fx.config.join(CREDENTIALS)).unwrap();
        std::fs::write(fx.home.join(".claude.json"), r#"{"userID":"u"}"#).unwrap();
        assert!(!master.names_account_login());
        seed_for_launch(&master, &fx.config, None, None, NOW, true).unwrap();
        assert_eq!(
            keys(&json(&fx.config.join(STATE))),
            vec!["hasCompletedOnboarding", "oauthAccount", "userID"],
            "the state seeded earlier is kept"
        );
    }

    /// Hub #6933 item 1 (invariant 6): a withdrawn copy keeps the seed
    /// marker, so the refresh recreates it, access-only; a copy is judged
    /// expired by its own `expiresAt`.
    #[test]
    fn a_withdrawn_copy_is_recreated_where_the_seed_marked_the_dir() {
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert!(fx.config.join(SEEDED_MARKER).is_file());
        assert!(hold_copy(&fx.sandbox, NOW).unwrap());
        assert!(!hold_copy(&fx.sandbox, LATER).unwrap());
        assert!(withdraw_login(&fx.sandbox).unwrap());
        assert!(!fx.config.join(CREDENTIALS).exists());
        assert!(hold_copy(&fx.sandbox, LATER).unwrap());
        assert_eq!(
            refresh_login(&fx.sandbox, &access("healed", LATER), LATER).unwrap(),
            Refreshed::Recreated
        );
        let copy = json(&fx.config.join(CREDENTIALS));
        assert_eq!(copy["claudeAiOauth"]["accessToken"], "healed");
        assert!(copy["claudeAiOauth"].get("refreshToken").is_none());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(fx.config.join(CREDENTIALS))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn master_follows_the_daemon_config_dir() {
        let home = Path::new("/home/op");
        assert_eq!(
            Master::resolve(home, None),
            Master {
                dir: home.join(".claude"),
                state_file: home.join(".claude.json"),
            }
        );
        assert_eq!(
            Master::resolve(home, Some(PathBuf::from("/cfg"))),
            Master {
                dir: PathBuf::from("/cfg"),
                state_file: PathBuf::from("/cfg/.claude.json"),
            }
        );
        assert_eq!(
            Master::resolve(home, Some(PathBuf::from("rel"))).dir,
            home.join(".claude")
        );
    }

    #[test]
    fn a_reused_login_copy_is_restripped_and_made_private_again() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, Some(&fx.sandbox), None, NOW).unwrap();
        let copy = fx.config.join(CREDENTIALS);
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&fx.config, std::fs::Permissions::from_mode(0o755)).unwrap();
        seed(&master, &fx.config, Some(&fx.sandbox), None, NOW).unwrap();
        assert_eq!(mode(&copy), 0o600);
        assert_eq!(mode(&fx.config), 0o700);

        std::fs::write(&copy, login("planted", LATER + 1)).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&fx.config, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _guard = login_copy_lock();
        refresh_login(&fx.sandbox, &access("a1", LATER), LATER).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), access("a1", LATER));
        assert_eq!(mode(&copy), 0o600);
        assert_eq!(mode(&fx.config), 0o700);
    }

    #[test]
    fn a_held_copy_carrying_a_launch_without_the_operator_login_is_restripped() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        std::fs::remove_file(fx.home.join(".claude/.credentials.json")).unwrap();
        assert!(master.names_account_login());
        let copy = fx.config.join(CREDENTIALS);
        std::fs::write(&copy, login("retained", LATER)).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&fx.config, std::fs::Permissions::from_mode(0o755)).unwrap();
        seed(&master, &fx.config, None, None, NOW).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), access("retained", LATER));
        assert_eq!(mode(&copy), 0o600);
        assert_eq!(mode(&fx.config), 0o700);
    }

    #[test]
    fn a_held_copy_the_sweep_keeps_is_restripped_and_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let fx = fixture();
        let master = Master::resolve(&fx.home, None);
        seed(&master, &fx.config, None, None, NOW).unwrap();
        let copy = fx.config.join(CREDENTIALS);
        std::fs::write(&copy, login("retained", LATER)).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&fx.config, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(hold_copy(&fx.sandbox, NOW).unwrap());
        assert_eq!(std::fs::read(&copy).unwrap(), access("retained", LATER));
        assert_eq!(mode(&copy), 0o600);
        assert_eq!(mode(&fx.config), 0o700);

        std::fs::write(
            &copy,
            r#"{"claudeAiOauth":{"refreshToken":"synthetic-refresh"}}"#,
        )
        .unwrap();
        assert!(!hold_copy(&fx.sandbox, NOW).unwrap());
    }
}
