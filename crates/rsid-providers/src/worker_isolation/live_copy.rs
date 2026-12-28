//! The login copies of this daemon's live fenced runs (hub #9750). A launch
//! records its copy here; only recorded copies are renewed, each from its own
//! provider's login, so nothing in a sandbox decides what is written.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use uuid::Uuid;

use super::claude_config::{self, Master, SCRATCH_NAME, fs, split_config_dir};
use super::login_refresh::LoginRefresher;
use super::{agy_home, codex_home};

/// How often the live copies are renewed, and the most the daemon's
/// environment can ask for.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// The operator's login a run's copy came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Claude(Master),
    Codex(PathBuf),
    Agy(PathBuf),
}

/// Where each provider's copy is below a sandbox: Claude, Codex, Antigravity.
#[rustfmt::skip]
const COPIES: [(&[&str], &str); 3] = [
    (&[SCRATCH_NAME, claude_config::DIR_NAME], claude_config::CREDENTIALS),
    (&[SCRATCH_NAME, codex_home::DIR_NAME], codex_home::AUTH),
    (&[SCRATCH_NAME, agy_home::DIR_NAME, agy_home::GEMINI_DIR, agy_home::CLI_DIR], agy_home::TOKEN),
];

impl Source {
    const fn copy(&self) -> (&'static [&'static str], &'static str) {
        match self {
            Self::Claude(_) => COPIES[0],
            Self::Codex(_) => COPIES[1],
            Self::Agy(_) => COPIES[2],
        }
    }

    /// The access-only login and its expiry, `None` when it cannot be read
    /// now or is no longer usable.
    fn read(&self) -> Option<(Vec<u8>, i64)> {
        let now = chrono::Utc::now();
        let (bytes, expires_at_ms) = match self {
            Self::Claude(master) => match master.login() {
                Ok(claude_config::Login::Access {
                    bytes,
                    expires_at_ms,
                }) => (bytes, expires_at_ms),
                _ => return None,
            },
            Self::Codex(home) => match codex_home::read_login(home, &now.to_rfc3339()) {
                Ok(codex_home::Login::Access {
                    bytes,
                    expires_at_ms,
                    ..
                }) => (bytes, expires_at_ms.unwrap_or(i64::MAX)),
                _ => return None,
            },
            Self::Agy(cli) => {
                let login = agy_home::read_login(cli).ok().flatten()?;
                (login.bytes, login.expires_at_ms)
            }
        };
        (expires_at_ms > now.timestamp_millis()).then_some((bytes, expires_at_ms))
    }
}

struct Live {
    session: Uuid,
    source: Source,
    sandbox: PathBuf,
    /// Codex reads its login through a second directory outside the sandbox.
    launch_home: Option<PathBuf>,
    /// The expiry of the newest login written: an older one never replaces it.
    expires_at_ms: i64,
}

static LIVE: Mutex<Vec<Live>> = Mutex::new(Vec::new());

fn live() -> MutexGuard<'static, Vec<Live>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Record the run whose seed just placed a copy, expiring at `expires_at_ms`,
/// in the config dir `dir`.
pub(crate) fn begin(session: Option<Uuid>, source: Source, dir: &Path, expires_at_ms: i64) {
    let (Some(session), Ok((sandbox, ..))) = (session, split_config_dir(dir)) else {
        return;
    };
    let mut live = live();
    live.retain(|run| run.session != session);
    live.push(Live {
        session,
        sandbox: sandbox.to_path_buf(),
        source,
        launch_home: None,
        expires_at_ms,
    });
}

/// The launch home the run of `session` reads its Codex login through.
pub(crate) fn add_launch_home(session: Option<Uuid>, home: &Path) {
    if let Some(run) = live().iter_mut().find(|run| Some(run.session) == session) {
        run.launch_home = Some(home.to_path_buf());
    }
}

/// Remove the copy and half-written ones from the directory `names` below
/// `root`, never through a symlink. Each name is tried on its own.
fn remove_in(root: &Path, names: &[&str], copy: &str) -> Result<(), String> {
    let Some(dir) = fs::open_existing(root, names)? else {
        return Ok(());
    };
    let mut errors = Vec::new();
    errors.extend(dir.remove(copy).err());
    // Listed by path; each removal goes through the descriptor above.
    let path = names
        .iter()
        .fold(root.to_path_buf(), |path, name| path.join(name));
    let staged = format!(".{copy}.rsi-seed-");
    match std::fs::read_dir(&path) {
        Ok(entries) => {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && name.starts_with(&staged)
                {
                    errors.extend(dir.remove(name).err());
                }
            }
        }
        Err(error) => errors.push(format!("{}: {error}", path.display())),
    }
    joined(errors)
}

fn joined(errors: Vec<String>) -> Result<(), String> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// The run of `session` ended or never started: its record goes, then each of
/// its copies.
///
/// # Errors
/// The copies that could not be removed, after every one was tried.
pub fn end_run(session: Uuid) -> Result<(), String> {
    let run = {
        let mut live = live();
        let Some(index) = live.iter().position(|run| run.session == session) else {
            return Ok(());
        };
        live.remove(index)
    };
    let (names, copy) = run.source.copy();
    let mut errors = Vec::new();
    errors.extend(remove_in(&run.sandbox, names, copy).err());
    if let Some(home) = &run.launch_home {
        errors.extend(remove_in(home, &[], codex_home::AUTH).err());
    }
    joined(errors)
}

/// Give every live run the operator's current login. A login that cannot be
/// read leaves the copy as it is.
fn renew() {
    let runs: Vec<(Uuid, Source)> = live()
        .iter()
        .map(|run| (run.session, run.source.clone()))
        .collect();
    for (session, source) in runs {
        let Some((bytes, expires_at_ms)) = source.read() else {
            continue;
        };
        let mut live = live();
        let Some(run) = live.iter_mut().find(|run| {
            run.session == session && run.source == source && run.expires_at_ms <= expires_at_ms
        }) else {
            continue;
        };
        let (names, copy) = source.copy();
        let written = fs::open_existing(&run.sandbox, names)
            .and_then(|dir| dir.map_or(Ok(()), |dir| dir.write(copy, &bytes)));
        match written {
            Ok(()) => run.expires_at_ms = expires_at_ms,
            Err(detail) => tracing::warn!(%session, %detail, "a login copy was not renewed"),
        }
    }
}

/// Remove every login copy below the sandboxes of `sandboxes` and the Codex
/// launch homes, whatever their session's state. Called at start-up, before
/// any run of this daemon exists.
pub fn remove_left_copies(sandboxes: &Path) {
    let remove = |root: PathBuf, names: &[&str], copy: &str| {
        let root = root.as_path();
        if let Err(detail) = remove_in(root, names, copy) {
            tracing::warn!(root = %root.display(), %detail, "a login copy was not removed");
        }
    };
    let entries = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten();
    for sandbox in entries(sandboxes) {
        for (names, copy) in COPIES {
            remove(sandbox.path(), names, copy);
        }
    }
    let Some(anchors) = super::anchors() else {
        return;
    };
    for state in [anchors.daemon_state_dir, Some(anchors.data_dir)]
        .into_iter()
        .flatten()
    {
        for home in entries(&state.join("turns")) {
            let name = home.file_name();
            if name
                .to_string_lossy()
                .starts_with(codex_home::LAUNCH_PREFIX)
            {
                remove(home.path(), &[], codex_home::AUTH);
            }
        }
    }
}

/// Every `interval`: renew the live copies and, when due, let the operator's
/// own CLI renew the Claude login (never two runs at once). Codex and
/// Antigravity logins are only read.
pub async fn run_live_copy_loop(interval: Duration) {
    let refresher = Arc::new(LoginRefresher::for_this_host());
    let master = super::anchors().map(|anchors| {
        let configured = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
        Master::resolve(&anchors.home, configured)
    });
    loop {
        tokio::time::sleep(interval).await;
        let claude_live = live()
            .iter()
            .any(|run| matches!(run.source, Source::Claude(_)));
        if (claude_live || super::mode() == WorkerFsIsolationMode::Enforce)
            && let Some(master) = master.clone()
        {
            // Apart from the renewals: the CLI's run can take a while, and
            // the refresher itself keeps a second one from starting.
            let refresher = Arc::clone(&refresher);
            tokio::spawn(async move { refresher.tick(&master).await });
        }
        if let Err(error) = tokio::task::spawn_blocking(renew).await {
            tracing::warn!(%error, "the login copies were not renewed");
        }
    }
}
