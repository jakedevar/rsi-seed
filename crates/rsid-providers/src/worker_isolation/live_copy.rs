//! The login copies of this daemon's live fenced runs (hub #9750).
//!
//! The launch seed writes a run's copy and records it here: the session, the
//! operator's login it came from and the directory the daemon made for it.
//! Only those copies are renewed, and only from that provider's login, so
//! nothing a session writes in its sandbox decides what the daemon writes.
//! The copies go when the run ends; what a killed daemon left goes at the next
//! start, by the daemon's fixed names.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use uuid::Uuid;

use super::claude_config::{self, Master, SCRATCH_NAME, SEEDED_MARKER, fs, split_config_dir};
use super::login_refresh::LoginRefresher;
use super::{agy_home, codex_home};

/// The operator's login a run's copy came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Claude(Master),
    Codex(PathBuf),
    Agy(PathBuf),
}

const CLAUDE: &[&str] = &[SCRATCH_NAME, claude_config::DIR_NAME];
const CODEX: &[&str] = &[SCRATCH_NAME, codex_home::DIR_NAME];
const AGY: &[&str] = &[
    SCRATCH_NAME,
    agy_home::DIR_NAME,
    agy_home::GEMINI_DIR,
    agy_home::CLI_DIR,
];
/// Where each provider's copy is below a sandbox.
const COPIES: [(&[&str], &str); 3] = [
    (CLAUDE, claude_config::CREDENTIALS),
    (CODEX, codex_home::AUTH),
    (AGY, agy_home::TOKEN),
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

/// Record the run whose seed just ran for the config dir `dir`, when the seed
/// left a login copy there.
pub(crate) fn begin(session: Option<Uuid>, source: Source, dir: &Path) {
    let Some(session) = session else {
        return;
    };
    let expires_at_ms = source.read().map_or(0, |(_, expires)| expires);
    let mut live = live();
    live.retain(|run| run.session != session);
    let Ok((sandbox, ..)) = split_config_dir(dir) else {
        return;
    };
    let (names, copy) = source.copy();
    let copied = fs::open_existing(sandbox, names)
        .and_then(|dir| dir.map_or(Ok(false), |dir| dir.exists(copy)));
    // A dir that cannot be inspected is recorded, so the end of the run
    // tries its removal again and reports why it could not.
    if copied.unwrap_or(true) {
        live.push(Live {
            session,
            sandbox: sandbox.to_path_buf(),
            source,
            launch_home: None,
            expires_at_ms,
        });
    }
}

/// The launch home the run of `session` reads its Codex login through.
pub(crate) fn add_launch_home(session: Option<Uuid>, home: &Path) {
    if let Some(run) = live().iter_mut().find(|run| Some(run.session) == session) {
        run.launch_home = Some(home.to_path_buf());
    }
}

/// Remove the copy, a half-written one and the seed marker from the directory
/// `names` below `root`, never through a symlink.
fn remove_in(root: &Path, names: &[&str], copy: &str) -> Result<(), String> {
    let Some(dir) = fs::open_existing(root, names)? else {
        return Ok(());
    };
    dir.remove(copy)?;
    dir.remove(SEEDED_MARKER)?;
    // Listed by path; each removal goes through the descriptor above.
    let path = names
        .iter()
        .fold(root.to_path_buf(), |path, name| path.join(name));
    let staged = format!(".{copy}.rsi-seed-");
    for entry in std::fs::read_dir(&path).map_err(|error| format!("{}: {error}", path.display()))? {
        let entry = entry.map_err(|error| format!("{}: {error}", path.display()))?;
        if let Some(name) = entry.file_name().to_str()
            && name.starts_with(&staged)
        {
            dir.remove(name)?;
        }
    }
    Ok(())
}

/// The run of `session` ended or never started: its copies and its record go.
///
/// # Errors
/// A planted symlink where a directory belongs, or an I/O error; the run
/// stays recorded.
pub fn end_run(session: Uuid) -> Result<(), String> {
    let mut live = live();
    let Some(index) = live.iter().position(|run| run.session == session) else {
        return Ok(());
    };
    let run = &live[index];
    let (names, copy) = run.source.copy();
    remove_in(&run.sandbox, names, copy)?;
    if let Some(home) = &run.launch_home {
        remove_in(home, &[], codex_home::AUTH)?;
    }
    live.remove(index);
    Ok(())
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
    let remove = |root: &Path, names: &[&str], copy: &str| {
        if let Err(detail) = remove_in(root, names, copy) {
            tracing::warn!(root = %root.display(), %detail, "a login copy was not removed");
        }
    };
    let entries = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
    };
    for sandbox in entries(sandboxes) {
        for (names, copy) in COPIES {
            remove(&sandbox.path(), names, copy);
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
                .to_str()
                .is_some_and(|name| name.starts_with(codex_home::LAUNCH_PREFIX))
            {
                remove(&home.path(), &[], codex_home::AUTH);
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
