//! #7697: the per-sandbox `CODEX_HOME` of an enforced Codex or CodexAppServer launch.
//! #7697: `<sandbox>/.rsi-tmp/codex-home` holds an access-only copy of the operator's `auth.json`.
//! #7714: only the ChatGPT access token is copied; an API key or a secret-bearing config key never is.
//! #9505: Codex runs on a separate launch home under the daemon's `turns/`, outside every root its shell sandbox may write.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use rsi_common::worker_fs_isolation::{WorkerFsIsolationMode, canonical_prefix};
use serde_json::{Map, Value};

use super::claude_config::{
    self, LOGIN_MIN_REMAINING, SCRATCH_NAME, SEEDED_MARKER, SeedError, fs, read_capped,
};

pub(crate) const DIR_NAME: &str = "codex-home";
pub(crate) const AUTH: &str = "auth.json";
const CONFIG: &str = "config.toml";
const ENV_FILE: &str = ".env";
const SESSIONS: &str = "sessions";
// The seed's own marker name: its reclaim never takes an old harness launch
// home, which carries another, for one of its own (#9518).
const OWNER: &str = ".seed-sandbox-root";
pub(crate) const LAUNCH_PREFIX: &str = "codex-home-";
const OPEN_SUFFIX: &str = "-open";
const OPEN_MODE: &str = "danger-full-access";
const RECLAIM_PER_LAUNCH: usize = 4;
const MAX_AUTH_BYTES: u64 = 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const TOKENS_KEPT: &[&str] = &["id_token", "access_token", "account_id"];
const CONFIG_KEPT: &[&str] = &[
    "model",
    "model_reasoning_effort",
    "model_reasoning_summary",
    "model_verbosity",
    "model_context_window",
    "model_auto_compact_token_limit",
    "model_supports_reasoning_summaries",
    "hide_agent_reasoning",
    "show_raw_agent_reasoning",
    "approval_policy",
    "sandbox_mode",
    "disable_response_storage",
    "project_doc_max_bytes",
];
const UNREADABLE_REREAD_PAUSE: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Login {
    Missing,
    Absent,
    ApiKeyOnly,
    Access {
        bytes: Vec<u8>,
        access_token: String,
        expires_at_ms: Option<i64>,
    },
}

pub(crate) fn operator_home(home: &Path, configured: Option<PathBuf>) -> PathBuf {
    rsid_ops::codex_home::resolve_codex_home(configured.map(Into::into), Some(home.to_path_buf()))
        .unwrap_or_else(|| home.join(".codex"))
}

pub(crate) fn jwt_expiry_ms(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    claims.get("exp")?.as_i64()?.checked_mul(1000)
}

/// # Errors
/// The operator's file is not a JSON object, or its `tokens` hold no access token.
pub(crate) fn access_only(master: Option<&[u8]>, now_rfc3339: &str) -> Result<Login, String> {
    let Some(bytes) = master else {
        return Ok(Login::Missing);
    };
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| "the operator's Codex auth.json is not JSON".to_string())?;
    let Some(object) = value.as_object() else {
        return Err("the operator's Codex auth.json is not a JSON object".into());
    };
    let api_key = object
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(|key| !key.is_empty());
    let Some(tokens) = object.get("tokens").filter(|tokens| !tokens.is_null()) else {
        return Ok(if api_key {
            Login::ApiKeyOnly
        } else {
            Login::Absent
        });
    };
    let Some(access_token) = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return Err("the operator's Codex login has no access token to copy".into());
    };
    let mut kept = Map::new();
    for key in TOKENS_KEPT {
        if let Some(field) = tokens.get(*key).filter(|field| field.is_string()) {
            kept.insert((*key).to_string(), field.clone());
        }
    }
    kept.insert("refresh_token".into(), Value::String(String::new()));
    let mut copy = Map::new();
    copy.insert("OPENAI_API_KEY".into(), Value::Null);
    copy.insert("tokens".into(), Value::Object(kept));
    copy.insert(
        "last_refresh".into(),
        Value::String(now_rfc3339.to_string()),
    );
    Ok(Login::Access {
        bytes: serde_json::to_vec_pretty(&Value::Object(copy))
            .map_err(|error| format!("cannot encode the Codex login copy: {error}"))?,
        access_token: access_token.to_string(),
        expires_at_ms: jwt_expiry_ms(access_token),
    })
}

fn held_token(bytes: &[u8]) -> Option<(String, Option<i64>)> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let token = value
        .get("tokens")?
        .get("access_token")?
        .as_str()?
        .to_string();
    let expires = jwt_expiry_ms(&token);
    Some((token, expires))
}

fn is_access_only(held: &[u8]) -> bool {
    let Some(last_refresh) = serde_json::from_slice::<Value>(held)
        .ok()
        .and_then(|value| {
            value
                .get("last_refresh")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
    else {
        return false;
    };
    matches!(
        access_only(Some(held), &last_refresh),
        Ok(Login::Access { bytes, .. }) if bytes == held
    )
}

pub(crate) fn safe_config(master: &[u8]) -> Vec<u8> {
    let mut copy = toml::Table::new();
    if let Ok(table) = std::str::from_utf8(master)
        .map_err(|_| ())
        .and_then(|text| text.parse::<toml::Table>().map_err(|_| ()))
    {
        for key in CONFIG_KEPT {
            if let Some(value) = table.get(*key).filter(|value| {
                matches!(
                    value,
                    toml::Value::String(_)
                        | toml::Value::Integer(_)
                        | toml::Value::Float(_)
                        | toml::Value::Boolean(_)
                )
            }) {
                copy.insert((*key).to_string(), value.clone());
            }
        }
    }
    copy.insert(
        "cli_auth_credentials_store".into(),
        toml::Value::String("file".into()),
    );
    toml::to_string(&copy).unwrap_or_default().into_bytes()
}

fn read_login(master_home: &Path, now_rfc3339: &str) -> Result<Login, String> {
    let bytes = read_capped(&master_home.join(AUTH), MAX_AUTH_BYTES)?;
    access_only(bytes.as_deref(), now_rfc3339)
}

/// # Errors
/// The detail of a refused launch when the token has less than `min` left.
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
        "the operator's Codex access token {state}, under the {}s a fenced launch needs; a fenced sandbox holds no refresh token, so refresh the operator's Codex login on the host (run codex there) and relaunch",
        min.as_secs()
    ))
}

pub(crate) struct Seed<'a> {
    pub master_home: &'a Path,
    pub dir: &'a Path,
    pub now_ms: i64,
    pub now_rfc3339: &'a str,
    pub account_route: bool,
}

/// # Errors
/// [`SeedError::Login`] or [`SeedError::Refused`] for an unusable operator login, [`SeedError::Prepare`] for a sandbox step.
pub(crate) fn seed_for_launch(seed: &Seed<'_>) -> Result<(), SeedError> {
    if seed.master_home == seed.dir {
        return Err(SeedError::Prepare(
            "the daemon's CODEX_HOME is this sandbox's own Codex home".into(),
        ));
    }
    let login = if seed.account_route {
        let first = read_login(seed.master_home, seed.now_rfc3339);
        let login = if matches!(first, Ok(Login::Missing) | Err(_)) {
            std::thread::sleep(UNREADABLE_REREAD_PAUSE);
            read_login(seed.master_home, seed.now_rfc3339)
        } else {
            first
        };
        login.map_err(SeedError::Login)?
    } else {
        Login::Absent
    };
    match &login {
        Login::Access {
            expires_at_ms: Some(expires_at_ms),
            ..
        } => require_remaining(*expires_at_ms, seed.now_ms, LOGIN_MIN_REMAINING)
            .map_err(SeedError::Login)?,
        Login::Missing => {
            return Err(SeedError::Login(format!(
                "the operator's Codex login {} is missing; a fenced Codex launch needs a file-stored login (cli_auth_credentials_store = \"file\"), so run codex login on the host and relaunch",
                seed.master_home.join(AUTH).display()
            )));
        }
        Login::ApiKeyOnly => {
            return Err(SeedError::Refused(
                "the operator's Codex login is an API key, which is never copied into a fenced sandbox; log the operator's codex in with a ChatGPT account, or keep worker_fs_isolation off for Codex".into(),
            ));
        }
        Login::Access { .. } | Login::Absent => {}
    }
    let (root, scratch, name) =
        claude_config::split_config_dir(seed.dir).map_err(SeedError::Prepare)?;
    let home = fs::open_config_dir(root, scratch, name).map_err(SeedError::Prepare)?;
    {
        let _guard = claude_config::login_copy_lock();
        let marked = home.exists(SEEDED_MARKER).map_err(SeedError::Prepare)?;
        match &login {
            Login::Access { .. } => {
                place(&home, &login).map_err(SeedError::Prepare)?;
                if !marked {
                    home.write(SEEDED_MARKER, b"").map_err(SeedError::Prepare)?;
                }
            }
            _ if marked => {
                home.remove(AUTH).map_err(SeedError::Prepare)?;
                home.remove(SEEDED_MARKER).map_err(SeedError::Prepare)?;
            }
            _ => {}
        }
        claude_config::note_seeded(root);
    }
    // #9505: Codex reads its configuration from the launch home, so no copy stays where the session can write.
    home.remove(CONFIG).map_err(SeedError::Prepare)?;
    if !home.exists(SESSIONS).map_err(SeedError::Prepare)? {
        home.ensure_dir(SESSIONS).map_err(SeedError::Prepare)?;
    }
    Ok(())
}

pub(crate) struct LaunchHome<'a> {
    pub turns: &'a Path,
    pub state_home: &'a Path,
    pub sandbox_root: &'a Path,
    pub master_home: &'a Path,
    pub args: &'a [&'a OsStr],
}

// #9505: a launch whose shell runs unsandboxed can write any home, so it never shares one with a sandboxed launch.
pub(crate) fn unsandboxed_launch(args: &[&OsStr], seeded_config: &[u8]) -> bool {
    let args: Vec<&str> = args.iter().filter_map(|arg| arg.to_str()).collect();
    let mut mode = None;
    for (index, arg) in args.iter().enumerate() {
        let next = args.get(index + 1).copied();
        match *arg {
            "--dangerously-bypass-approvals-and-sandbox" | "--yolo" => return true,
            "--sandbox" | "-s" => mode = next.or(mode),
            "-c" | "--config" => {
                if let Some(value) = next.and_then(|pair| pair.strip_prefix("sandbox_mode=")) {
                    mode = Some(value.trim_matches(|c| c == '"' || c == '\''));
                }
            }
            other => {
                if let Some(value) = other.strip_prefix("--sandbox=") {
                    mode = Some(value);
                }
            }
        }
    }
    match mode {
        Some(mode) => mode == OPEN_MODE,
        None => std::str::from_utf8(seeded_config)
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .is_some_and(|table| {
                table.get("sandbox_mode").and_then(toml::Value::as_str) == Some(OPEN_MODE)
            }),
    }
}

pub(crate) fn launch_home_path(turns: &Path, state_home: &Path, unsandboxed: bool) -> PathBuf {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(state_home.as_os_str().as_encoded_bytes());
    let suffix = if unsandboxed { OPEN_SUFFIX } else { "" };
    turns.join(format!(
        "{LAUNCH_PREFIX}{}{suffix}",
        hex::encode(&digest[..16])
    ))
}

const ROOTS_OVERRIDE: &str = "sandbox_workspace_write.writable_roots=";

/// # Errors
/// The detail of a refused launch when the write roots the launch names cannot be read.
// #9505: every directory the Codex shell sandbox may write, as given and as resolved.
pub(crate) fn shell_write_roots(
    args: &[&OsStr],
    working_dir: &Path,
    tmpdirs: &[Option<&Path>],
) -> Result<Vec<PathBuf>, String> {
    let mut roots = vec![working_dir.to_path_buf(), PathBuf::from("/tmp")];
    roots.extend(tmpdirs.iter().flatten().map(|dir| dir.to_path_buf()));
    let args: Vec<&str> = args.iter().filter_map(|arg| arg.to_str()).collect();
    for pair in args.windows(2) {
        let Some(list) = Some(pair[1])
            .filter(|_| matches!(pair[0], "-c" | "--config"))
            .and_then(|setting| setting.strip_prefix(ROOTS_OVERRIDE))
        else {
            continue;
        };
        let named: Option<Vec<PathBuf>> = format!("roots = {list}")
            .parse::<toml::Table>()
            .ok()
            .and_then(|table| table.get("roots")?.as_array().cloned())
            .and_then(|values| {
                values
                    .iter()
                    .map(|value| value.as_str().map(PathBuf::from))
                    .collect()
            });
        roots.extend(named.ok_or_else(|| {
            format!("the launch's Codex write roots cannot be read: {ROOTS_OVERRIDE}{list}")
        })?);
    }
    let resolved: Vec<PathBuf> = roots.iter().map(|root| canonical_prefix(root)).collect();
    roots.extend(resolved);
    roots.sort();
    roots.dedup();
    Ok(roots)
}

/// # Errors
/// The detail of a refused launch when every candidate lies inside a write root.
// #9505: the first daemon directory outside every write root; a launch is refused when there is none.
pub(crate) fn protected_turns(
    candidates: &[Option<PathBuf>],
    write_roots: &[PathBuf],
) -> Result<PathBuf, String> {
    let mut inside = Vec::new();
    for candidate in candidates.iter().flatten() {
        let forms = [candidate.clone(), canonical_prefix(candidate)];
        let root = write_roots
            .iter()
            .find(|root| forms.iter().any(|form| form.starts_with(root)));
        match root {
            None => return Ok(candidate.clone()),
            Some(root) => {
                let line = format!("{} is inside {}", candidate.display(), root.display());
                if !inside.contains(&line) {
                    inside.push(line);
                }
            }
        }
    }
    Err(format!(
        "the Codex launch home has no place outside the directories the Codex shell sandbox may write ({}); move the daemon socket or data directory out of them",
        inside.join("; ")
    ))
}

/// # Errors
/// The detail of a refused launch when the launch home cannot be prepared.
pub(crate) fn prepare_launch_home(launch: &LaunchHome<'_>) -> Result<PathBuf, String> {
    let config = read_capped(&launch.master_home.join(CONFIG), MAX_CONFIG_BYTES)?
        .map(|master| safe_config(&master))
        .unwrap_or_else(|| safe_config(b""));
    let path = launch_home_path(
        launch.turns,
        launch.state_home,
        unsandboxed_launch(launch.args, &config),
    );
    let state = launch
        .turns
        .parent()
        .ok_or_else(|| format!("{} has no parent", launch.turns.display()))?;
    let (turns_name, name) = launch
        .turns
        .file_name()
        .and_then(|name| name.to_str())
        .zip(path.file_name().and_then(|name| name.to_str()))
        .ok_or_else(|| format!("{} has no usable name", path.display()))?;
    rsid_core::private_state::create_private_dir_all(launch.turns)
        .map_err(|error| format!("create {}: {error}", launch.turns.display()))?;
    let home = fs::open_chain(state, &[turns_name], Some(name))?;
    home.link(SESSIONS, &launch.state_home.join(SESSIONS), true)?;
    home.link(AUTH, &launch.state_home.join(AUTH), true)?;
    home.remove(ENV_FILE)?;
    home.write(CONFIG, &config)?;
    if let Some(root) = launch.sandbox_root.to_str() {
        home.write(OWNER, root.as_bytes())?;
    }
    reclaim_launch_homes(launch.turns, launch.state_home);
    Ok(path)
}

/// Remove what the launch homes of the sandbox at `root` hold as its login. It
/// is a link into the sandbox until Codex replaces it with a file of its own.
pub(crate) fn remove_launch_logins(turns: &[PathBuf], root: &Path) -> Result<(), String> {
    let state_home = root.join(SCRATCH_NAME).join(DIR_NAME);
    let mut removed = Ok(());
    for turns in turns {
        let (Some(state), Some(turns_name)) = (
            turns.parent(),
            turns.file_name().and_then(|name| name.to_str()),
        ) else {
            continue;
        };
        for open in [false, true] {
            let path = launch_home_path(turns, &state_home, open);
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let tried = fs::open_existing(state, &[turns_name, name])
                .and_then(|home| home.map_or(Ok(()), |home| home.remove(AUTH).map(drop)));
            removed = removed.and(tried);
        }
    }
    removed
}

fn reclaim_launch_homes(turns: &Path, state_home: &Path) {
    let keep = [true, false].map(|open| launch_home_path(turns, state_home, open));
    let Ok(entries) = std::fs::read_dir(turns) else {
        return;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        if removed == RECLAIM_PER_LAUNCH {
            break;
        }
        let path = entry.path();
        let named = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(LAUNCH_PREFIX));
        if !named || keep.contains(&path) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(Some(owner)) = read_capped(&path.join(OWNER), 4096) else {
            continue;
        };
        let Ok(root) = String::from_utf8(owner).map(PathBuf::from) else {
            continue;
        };
        let gone = root.is_absolute()
            && matches!(root.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
        if gone {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => removed += 1,
                Err(error) => {
                    tracing::warn!(home = %path.display(), %error, "could not remove a Codex launch home whose sandbox is gone");
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placed {
    Unchanged,
    KeptNewer,
    Written,
    Removed,
    Nothing,
}

fn place(home: &fs::Dir, login: &Login) -> Result<Placed, String> {
    let placed = match login {
        Login::Missing | Login::ApiKeyOnly => return Ok(Placed::Nothing),
        Login::Absent => {
            return Ok(if home.remove(AUTH)? {
                Placed::Removed
            } else {
                Placed::Nothing
            });
        }
        Login::Access {
            bytes,
            access_token,
            expires_at_ms,
        } => {
            let held = home.read(AUTH, MAX_AUTH_BYTES)?;
            let kept = held
                .as_deref()
                .filter(|held| is_access_only(held))
                .and_then(|held| {
                    let (token, held_expiry) = held_token(held)?;
                    if &token == access_token {
                        return Some(Placed::Unchanged);
                    }
                    let (Some(held_expiry), Some(expires)) = (held_expiry, expires_at_ms) else {
                        return None;
                    };
                    (held_expiry > *expires).then_some(Placed::KeptNewer)
                });
            match kept {
                Some(kept) => kept,
                None => {
                    home.write(AUTH, bytes)?;
                    Placed::Written
                }
            }
        }
    };
    home.restrict_file(AUTH)?;
    Ok(placed)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexLoginSweep {
    pub removed: u64,
    pub refreshed: u64,
    pub expired: u64,
    pub held: u64,
    pub errors: u64,
}

pub(crate) fn sweep_with(
    mode: WorkerFsIsolationMode,
    roots: &BTreeMap<&PathBuf, bool>,
    master_home: Option<&Path>,
    now_ms: i64,
    now_rfc3339: &str,
) -> CodexLoginSweep {
    let enforce = mode == WorkerFsIsolationMode::Enforce;
    let master = master_home
        .filter(|_| enforce)
        .map(|home| read_login(home, now_rfc3339));
    let usable = match &master {
        Some(Ok(login @ Login::Absent)) => Some(login),
        Some(Ok(
            login @ Login::Access {
                expires_at_ms: None,
                ..
            },
        )) => Some(login),
        Some(Ok(
            login @ Login::Access {
                expires_at_ms: Some(expires),
                ..
            },
        )) if *expires > now_ms => Some(login),
        _ => None,
    };
    let withdraw = matches!(&master, Some(Ok(Login::ApiKeyOnly)));
    let mut report = CodexLoginSweep::default();
    for (root, any_live) in roots {
        let outcome = fs::open_existing(root, &[SCRATCH_NAME, DIR_NAME]).and_then(|home| {
            let Some(home) = home else {
                return Ok(());
            };
            let _guard = claude_config::login_copy_lock();
            if !home.exists(SEEDED_MARKER)? {
                return Ok(());
            }
            home.restrict_dir()?;
            let keep = enforce && (*any_live || claude_config::seeded_recently(root));
            if !keep {
                report.removed += u64::from(home.remove(AUTH)?);
                home.remove(SEEDED_MARKER)?;
                return Ok(());
            }
            if withdraw {
                report.removed += u64::from(home.remove(AUTH)?);
                return Ok(());
            }
            if let Some(login) = usable {
                match place(&home, login)? {
                    Placed::Written => report.refreshed += 1,
                    Placed::Removed => report.removed += 1,
                    Placed::Unchanged | Placed::KeptNewer | Placed::Nothing => {}
                }
                return Ok(());
            }
            let held = home.read(AUTH, MAX_AUTH_BYTES)?;
            let expired = held
                .as_deref()
                .and_then(held_token)
                .and_then(|(_, expires)| expires)
                .is_some_and(|expires| expires <= now_ms);
            let unreadable = held.is_none() && home.exists(AUTH)?;
            if expired || unreadable || held.as_deref().is_some_and(|held| !is_access_only(held)) {
                report.expired += u64::from(home.remove(AUTH)?);
            } else {
                home.restrict_file(AUTH)?;
                report.held += 1;
            }
            Ok(())
        });
        if let Err(detail) = outcome {
            report.errors += 1;
            tracing::warn!(root = %root.display(), %detail, "worker_fs_isolation could not reach a sandbox Codex login copy");
        }
    }
    report
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const NOW: &str = "2026-11-24T00:00:00.000000000Z";
    const NOW_MS: i64 = 1_795_000_000_000;

    fn jwt(exp_ms: i64) -> String {
        let claims = serde_json::json!({"exp": exp_ms / 1000});
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap());
        format!("eyJhbGciOiJub25lIn0.{payload}.sig")
    }

    fn chatgpt_login(exp_ms: i64) -> String {
        serde_json::json!({
            "OPENAI_API_KEY": "sk-synthetic-key",
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "synthetic-id",
                "access_token": jwt(exp_ms),
                "refresh_token": "synthetic-refresh",
                "account_id": "acct-1",
            },
            "last_refresh": "2026-11-01T00:00:00Z",
            "extra_field": "operator-only",
        })
        .to_string()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        master: PathBuf,
        sandbox: PathBuf,
        home: PathBuf,
    }

    fn fixture(auth: Option<&str>) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let master = root.join("op/.codex");
        let sandbox = root.join("sandbox");
        std::fs::create_dir_all(&master).unwrap();
        std::fs::create_dir_all(sandbox.join(SCRATCH_NAME)).unwrap();
        if let Some(auth) = auth {
            std::fs::write(master.join(AUTH), auth).unwrap();
        }
        let home = sandbox.join(SCRATCH_NAME).join(DIR_NAME);
        Fixture {
            _dir: dir,
            master,
            sandbox,
            home,
        }
    }

    fn seed(fixture: &Fixture, account_route: bool) -> Result<(), SeedError> {
        seed_for_launch(&Seed {
            master_home: &fixture.master,
            dir: &fixture.home,
            now_ms: NOW_MS,
            now_rfc3339: NOW,
            account_route,
        })
    }

    fn turns(fixture: &Fixture) -> PathBuf {
        fixture.master.parent().unwrap().join("state/turns")
    }

    fn launch(fixture: &Fixture, args: &[&str]) -> Result<PathBuf, String> {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        prepare_launch_home(&LaunchHome {
            turns: &turns(fixture),
            state_home: &fixture.home,
            sandbox_root: &fixture.sandbox,
            master_home: &fixture.master,
            args: &args,
        })
    }

    fn json(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    fn live(fixture: &Fixture) -> BTreeMap<&PathBuf, bool> {
        [(&fixture.sandbox, true)].into_iter().collect()
    }

    #[test]
    fn the_copy_holds_the_access_token_only() {
        let fixture = fixture(Some(&chatgpt_login(NOW_MS + 3_600_000)));
        seed(&fixture, true).unwrap();
        let copy = json(&fixture.home.join(AUTH));
        assert_eq!(
            copy,
            serde_json::json!({
                "OPENAI_API_KEY": null,
                "tokens": {
                    "id_token": "synthetic-id",
                    "access_token": jwt(NOW_MS + 3_600_000),
                    "refresh_token": "",
                    "account_id": "acct-1",
                },
                "last_refresh": NOW,
            })
        );
        assert_eq!(mode(&fixture.home.join(AUTH)), 0o600);
        assert_eq!(mode(&fixture.home), 0o700);
        assert!(fixture.home.join(SEEDED_MARKER).exists());
    }

    #[test]
    fn an_api_key_only_login_is_refused_not_copied() {
        let fixture = fixture(Some(r#"{"OPENAI_API_KEY":"sk-synthetic","tokens":null}"#));
        match seed(&fixture, true) {
            Err(SeedError::Refused(detail)) => assert!(detail.contains("API key"), "{detail}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!fixture.home.exists());
    }

    #[test]
    fn the_config_copy_keeps_safe_scalars_and_drops_secret_tables() {
        let fixture = fixture(Some(&chatgpt_login(NOW_MS + 3_600_000)));
        std::fs::write(
            fixture.master.join(CONFIG),
            r#"model = "gpt-test"
approval_policy = "never"
experimental_bearer_token = "synthetic-bearer"
cli_auth_credentials_store = "keyring"
model_provider = "custom"

[mcp_servers.db]
command = "db-mcp"
env = { DB_PASSWORD = "synthetic-password" }

[model_providers.custom]
base_url = "https://example.invalid"
http_headers = { Authorization = "Bearer synthetic-header" }
"#,
        )
        .unwrap();
        std::fs::create_dir_all(&fixture.home).unwrap();
        std::fs::write(fixture.home.join(CONFIG), "model = \"stale\"\n").unwrap();
        seed(&fixture, true).unwrap();
        assert!(!fixture.home.join(CONFIG).exists());
        let home = launch(&fixture, &["exec", "--sandbox", "workspace-write"]).unwrap();
        let copy: toml::Table = std::fs::read_to_string(home.join(CONFIG))
            .unwrap()
            .parse()
            .unwrap();
        let expected: toml::Table = r#"model = "gpt-test"
approval_policy = "never"
cli_auth_credentials_store = "file"
"#
        .parse()
        .unwrap();
        assert_eq!(copy, expected);
    }

    #[test]
    fn the_launch_home_is_outside_the_sandbox_and_is_reset_at_every_launch_9505() {
        let fixture = fixture(Some(&chatgpt_login(NOW_MS + 3_600_000)));
        seed(&fixture, true).unwrap();
        let args = ["exec", "--sandbox", "workspace-write"];
        let home = launch(&fixture, &args).unwrap();
        assert_eq!(home.parent(), Some(turns(&fixture).as_path()));
        assert!(!home.starts_with(&fixture.sandbox));
        assert_eq!(mode(&home), 0o700);
        assert_eq!(
            std::fs::read_link(home.join(AUTH)).unwrap(),
            fixture.home.join(AUTH)
        );
        assert_eq!(
            std::fs::read_link(home.join(SESSIONS)).unwrap(),
            fixture.home.join(SESSIONS)
        );
        assert!(fixture.home.join(SESSIONS).is_dir());
        assert_eq!(
            json(&home.join(AUTH))["tokens"]["refresh_token"],
            Value::String(String::new())
        );
        assert_eq!(
            std::fs::read_to_string(home.join(CONFIG)).unwrap(),
            "cli_auth_credentials_store = \"file\"\n"
        );

        std::fs::write(home.join(ENV_FILE), "PATH=/planted\n").unwrap();
        std::fs::write(home.join(CONFIG), "sandbox_mode = \"danger-full-access\"\n").unwrap();
        std::fs::remove_file(home.join(AUTH)).unwrap();
        std::fs::write(home.join(AUTH), "{}").unwrap();
        std::fs::remove_file(home.join(SESSIONS)).unwrap();
        std::fs::create_dir(home.join(SESSIONS)).unwrap();
        std::fs::write(home.join(SESSIONS).join("planted.jsonl"), "{}\n").unwrap();
        assert_eq!(launch(&fixture, &args).unwrap(), home);
        assert!(!home.join(ENV_FILE).exists());
        assert_eq!(
            std::fs::read_to_string(home.join(CONFIG)).unwrap(),
            "cli_auth_credentials_store = \"file\"\n"
        );
        assert_eq!(
            std::fs::read_link(home.join(AUTH)).unwrap(),
            fixture.home.join(AUTH)
        );
        assert_eq!(
            std::fs::read_link(home.join(SESSIONS)).unwrap(),
            fixture.home.join(SESSIONS)
        );
    }

    #[test]
    fn an_unsandboxed_launch_never_shares_a_home_with_a_sandboxed_one_9505() {
        let os = |args: &[&'static str]| -> Vec<&'static OsStr> {
            args.iter().copied().map(OsStr::new).collect()
        };
        let open_config: &[u8] = b"sandbox_mode = \"danger-full-access\"\n";
        let cases: [(&[&'static str], &[u8], bool); 11] = [
            (&["exec", "--sandbox", "workspace-write"], b"", false),
            (&["exec", "--sandbox", "read-only"], open_config, false),
            (&["exec", "--sandbox", "danger-full-access"], b"", true),
            (&["exec", "--sandbox=danger-full-access"], b"", true),
            (&["exec", "-s", "danger-full-access"], b"", true),
            (
                &[
                    "exec",
                    "resume",
                    "t",
                    "-",
                    "-c",
                    "sandbox_mode=\"danger-full-access\"",
                ],
                b"",
                true,
            ),
            (
                &[
                    "exec",
                    "resume",
                    "t",
                    "-",
                    "-c",
                    "sandbox_mode=\"workspace-write\"",
                ],
                open_config,
                false,
            ),
            (
                &["exec", "--dangerously-bypass-approvals-and-sandbox"],
                b"",
                true,
            ),
            (&["app-server"], b"", false),
            (&["app-server"], open_config, true),
            (
                &[
                    "app-server",
                    "-c",
                    "model=\"sandbox_mode=danger-full-access\"",
                ],
                b"sandbox_mode = \"workspace-write\"\n",
                false,
            ),
        ];
        for (args, config, open) in cases {
            assert_eq!(unsandboxed_launch(&os(args), config), open, "{args:?}");
        }

        let fixture = fixture(None);
        seed(&fixture, false).unwrap();
        let sandboxed = launch(&fixture, &["exec", "--sandbox", "workspace-write"]).unwrap();
        let open = launch(&fixture, &["exec", "--sandbox", "danger-full-access"]).unwrap();
        assert_ne!(sandboxed, open);
        std::fs::write(open.join(ENV_FILE), "PATH=/planted\n").unwrap();
        std::fs::create_dir(open.join("rules")).unwrap();
        assert_eq!(
            launch(
                &fixture,
                &[
                    "exec",
                    "resume",
                    "t",
                    "-",
                    "-c",
                    "sandbox_mode=\"read-only\""
                ]
            )
            .unwrap(),
            sandboxed
        );
        assert!(!sandboxed.join(ENV_FILE).exists());
        assert!(!sandboxed.join("rules").exists());
        std::fs::write(fixture.master.join(CONFIG), open_config).unwrap();
        assert_eq!(launch(&fixture, &["app-server"]).unwrap(), open);
    }

    #[test]
    fn a_launch_home_is_never_placed_inside_a_shell_write_root_9505() {
        let os = |args: &[&'static str]| -> Vec<&'static OsStr> {
            args.iter().copied().map(OsStr::new).collect()
        };
        let sandbox = Path::new("/home/op/.rsi/sandboxes/aaaa");
        let scratch = sandbox.join(SCRATCH_NAME);
        let roots = shell_write_roots(
            &os(&[
                "exec",
                "--sandbox",
                "workspace-write",
                "-c",
                "sandbox_workspace_write.writable_roots=[\"/srv/build/slot\",\"/home/op/proj/.git/worktrees/aaaa\"]",
            ]),
            sandbox,
            &[Some(&scratch), Some(Path::new("/var/session-tmp")), None],
        )
        .unwrap();
        for root in [
            "/tmp",
            "/home/op/.rsi/sandboxes/aaaa",
            "/var/session-tmp",
            "/srv/build/slot",
            "/home/op/proj/.git/worktrees/aaaa",
        ] {
            assert!(roots.contains(&PathBuf::from(root)), "{root} {roots:?}");
        }
        let pick = |candidates: &[&str]| {
            let candidates: Vec<Option<PathBuf>> = candidates
                .iter()
                .map(|dir| Some(PathBuf::from(dir)))
                .collect();
            protected_turns(&candidates, &roots)
        };
        let data = "/home/op/.rsi/turns";
        assert_eq!(pick(&[data, data]).unwrap(), PathBuf::from(data));
        for inside in [
            "/tmp/rsi-socket/turns",
            "/home/op/.rsi/sandboxes/aaaa/state/turns",
            "/home/op/.rsi/sandboxes/aaaa/.rsi-tmp/turns",
            "/var/session-tmp/turns",
            "/srv/build/slot/state/turns",
            "/home/op/proj/.git/worktrees/aaaa/turns",
        ] {
            assert_eq!(
                pick(&[inside, data]).unwrap(),
                PathBuf::from(data),
                "{inside}"
            );
            let refused = pick(&[inside, "/tmp/rsi-data/turns"]).unwrap_err();
            assert!(
                refused.contains(&format!("{inside} is inside "))
                    && refused.contains("/tmp/rsi-data/turns is inside "),
                "{refused}"
            );
            assert!(pick(&[inside, inside]).unwrap_err().matches(inside).count() == 1);
        }
        assert_eq!(
            protected_turns(&[None, Some(PathBuf::from(data))], &roots).unwrap(),
            PathBuf::from(data)
        );
        assert!(protected_turns(&[None, None], &roots).is_err());
        let unreadable = shell_write_roots(
            &os(&[
                "exec",
                "-c",
                "sandbox_workspace_write.writable_roots=[not toml",
            ]),
            sandbox,
            &[],
        )
        .unwrap_err();
        assert!(unreadable.contains("cannot be read"), "{unreadable}");
    }

    #[test]
    fn a_launch_home_is_removed_once_its_sandbox_is_gone_9505() {
        let fixture = fixture(None);
        seed(&fixture, false).unwrap();
        let args = ["exec", "--sandbox", "workspace-write"];
        let home = launch(&fixture, &args).unwrap();
        let root = fixture.master.parent().unwrap().to_path_buf();
        let gone = root.join("gone-sandbox");
        let other = Fixture {
            _dir: tempfile::tempdir().unwrap(),
            master: fixture.master.clone(),
            sandbox: gone.clone(),
            home: gone.join(SCRATCH_NAME).join(DIR_NAME),
        };
        std::fs::create_dir_all(gone.join(SCRATCH_NAME)).unwrap();
        seed(&other, false).unwrap();
        let orphan = launch(&other, &args).unwrap();
        let unowned = turns(&fixture).join(format!("{LAUNCH_PREFIX}unowned"));
        let record = turns(&fixture).join("codex-record.json");
        std::fs::create_dir(&unowned).unwrap();
        std::fs::write(&record, "{}").unwrap();

        launch(&fixture, &args).unwrap();
        assert!(orphan.is_dir(), "a home whose sandbox still exists is kept");
        std::fs::remove_dir_all(&gone).unwrap();
        launch(&fixture, &args).unwrap();
        assert!(!orphan.exists());
        assert!(home.is_dir() && unowned.is_dir() && record.is_file());
    }

    #[test]
    fn a_reused_copy_is_restripped_and_made_private_again() {
        let fixture = fixture(Some(&chatgpt_login(NOW_MS + 3_600_000)));
        seed(&fixture, true).unwrap();
        let auth = fixture.home.join(AUTH);
        let mut widened = json(&auth);
        widened["tokens"]["refresh_token"] = Value::String("planted-refresh".into());
        std::fs::write(&auth, serde_json::to_vec(&widened).unwrap()).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&fixture.home, std::fs::Permissions::from_mode(0o755)).unwrap();
        seed(&fixture, true).unwrap();
        assert_eq!(json(&auth)["tokens"]["refresh_token"], "");
        assert_eq!(mode(&auth), 0o600);
        assert_eq!(mode(&fixture.home), 0o700);

        std::fs::write(&auth, serde_json::to_vec(&widened).unwrap()).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&fixture.home, std::fs::Permissions::from_mode(0o755)).unwrap();
        let report = sweep_with(
            WorkerFsIsolationMode::Enforce,
            &live(&fixture),
            Some(&fixture.master),
            NOW_MS,
            NOW,
        );
        assert_eq!(report.refreshed, 1, "{report:?}");
        assert_eq!(json(&auth)["tokens"]["refresh_token"], "");
        assert_eq!(mode(&auth), 0o600);
        assert_eq!(mode(&fixture.home), 0o700);
    }

    #[test]
    fn an_expiring_or_missing_login_refuses_the_seed() {
        let expiring = fixture(Some(&chatgpt_login(NOW_MS + 60_000)));
        match seed(&expiring, true) {
            Err(SeedError::Login(detail)) => assert!(detail.contains("expires in"), "{detail}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!expiring.home.exists());
        let missing = fixture(None);
        match seed(&missing, true) {
            Err(SeedError::Login(detail)) => assert!(detail.contains("missing"), "{detail}"),
            other => panic!("unexpected {other:?}"),
        }
        seed(&missing, false).unwrap();
        assert!(!missing.home.join(AUTH).exists());
    }

    #[test]
    fn a_planted_symlink_fails_the_seed() {
        let fixture = fixture(Some(&chatgpt_login(NOW_MS + 3_600_000)));
        let victim = fixture.sandbox.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::os::unix::fs::symlink(&victim, &fixture.home).unwrap();
        match seed(&fixture, true) {
            Err(SeedError::Prepare(detail)) => assert!(detail.contains("symlink"), "{detail}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!victim.join(AUTH).exists());
    }

    #[test]
    fn the_sweep_follows_the_operator_token_and_removes_ended_copies() {
        let fixture = fixture(Some(&chatgpt_login(NOW_MS + 3_600_000)));
        seed(&fixture, true).unwrap();
        std::fs::write(fixture.master.join(AUTH), chatgpt_login(NOW_MS + 7_200_000)).unwrap();
        let report = sweep_with(
            WorkerFsIsolationMode::Enforce,
            &live(&fixture),
            Some(&fixture.master),
            NOW_MS,
            NOW,
        );
        assert_eq!(report.refreshed, 1, "{report:?}");
        assert_eq!(
            json(&fixture.home.join(AUTH))["tokens"]["access_token"],
            jwt(NOW_MS + 7_200_000)
        );
        let report = sweep_with(
            WorkerFsIsolationMode::Off,
            &live(&fixture),
            None,
            NOW_MS,
            NOW,
        );
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(!fixture.home.join(AUTH).exists());
        assert!(!fixture.home.join(SEEDED_MARKER).exists());
    }

    #[test]
    fn a_home_rsi_never_seeded_is_left_untouched() {
        let fixture = fixture(Some(&chatgpt_login(NOW_MS + 7_200_000)));
        std::fs::create_dir_all(&fixture.home).unwrap();
        let auth = fixture.home.join(AUTH);
        std::fs::write(&auth, "worker-owned\n").unwrap();
        for mode in [
            WorkerFsIsolationMode::Off,
            WorkerFsIsolationMode::Probe,
            WorkerFsIsolationMode::Enforce,
        ] {
            let report = sweep_with(mode, &live(&fixture), Some(&fixture.master), NOW_MS, NOW);
            assert_eq!(report, CodexLoginSweep::default(), "{mode:?}");
            assert_eq!(std::fs::read_to_string(&auth).unwrap(), "worker-owned\n");
        }
        seed(&fixture, false).unwrap();
        assert_eq!(std::fs::read_to_string(&auth).unwrap(), "worker-owned\n");
    }

    #[test]
    fn jwt_expiry_reads_the_exp_claim_only() {
        assert_eq!(jwt_expiry_ms(&jwt(NOW_MS)), Some(NOW_MS));
        assert_eq!(jwt_expiry_ms("not-a-jwt"), None);
    }

    #[test]
    fn a_held_copy_without_the_operator_login_is_made_private_again() {
        let fixture = fixture(Some(&chatgpt_login(NOW_MS + 3_600_000)));
        seed(&fixture, true).unwrap();
        std::fs::remove_file(fixture.master.join(AUTH)).unwrap();
        let auth = fixture.home.join(AUTH);
        let before = std::fs::read(&auth).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&fixture.home, std::fs::Permissions::from_mode(0o755)).unwrap();
        let report = sweep_with(
            WorkerFsIsolationMode::Enforce,
            &live(&fixture),
            Some(&fixture.master),
            NOW_MS,
            NOW,
        );
        assert_eq!(report.held, 1, "{report:?}");
        assert_eq!(std::fs::read(&auth).unwrap(), before);
        assert_eq!(mode(&auth), 0o600);
        assert_eq!(mode(&fixture.home), 0o700);
    }
}
