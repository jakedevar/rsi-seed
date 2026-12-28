//! The lifetime of the per-sandbox login copy (hub #6921 items 1 and 2,
//! hardened by hub #6933).
//!
//! The launch seed (`claude_config::seed`) writes an access-only copy of the
//! operator's Claude login into `<sandbox>/.rsi-tmp/claude-config`, with a
//! seed marker beside it. The daemon runs this sweep once at start and then
//! every [`SWEEP_INTERVAL`] ([`sweep_interval`]) while the mode is not `off`
//! (and once more on the pass that sees the mode leave `enforce`), over the
//! sandbox roots the store still holds on disk:
//!
//! - mode not `enforce`: every copy and marker is removed;
//! - `enforce`, every session of the sandbox terminal (and no seed within
//!   `claude_config::SEED_GRACE`): the copy and marker are removed;
//! - `enforce`, a live session, the operator's login usable: the copy is
//!   replaced with the operator's current access-only login when that holds
//!   a token at least as new (never an older one over a newer one, compared
//!   by `expiresAt` under the lock, hub #6933 item 2), so a turn that runs
//!   past the token it started with picks up the refreshed one (the CLI
//!   re-reads its stored credentials after an authentication failure); a
//!   copy this sweep withdrew is recreated where the seed left its marker,
//!   so a healed operator login reaches running sandboxes without a relaunch;
//! - `enforce`, a live session, the operator's login unusable (missing,
//!   unparseable, without a token, expired): one failed pass removes
//!   nothing, since the operator's CLI may be replacing the file (hub #6933
//!   item 1); only a copy whose own `expiresAt` has passed is withdrawn. From
//!   the [`WITHDRAW_AFTER_FAILED_PASSES`]th consecutive failed pass on, live
//!   copies are withdrawn. Every withdrawal records the
//!   `worker_fs_isolation_login_expiring` login condition (status
//!   `login_conditions`, the `worker_fs_isolation_degraded` health
//!   condition; never `last_refusal`, hub #7013), so the failing turn is
//!   never a silent logout. A later pass that reads a usable login clears
//!   it;
//! - `enforce`, no Claude account login (a credentials file without
//!   `claudeAiOauth`: an API-key operator or one logged out; or no resolvable
//!   operator config): a settled state, not a failed pass (hub #7017). Every
//!   copy goes (a live sandbox keeps its seed marker, so a later account
//!   login reaches it), no failed pass is counted and the login condition is
//!   cleared.
//!
//! Every removal and replacement goes through the same descriptor-bound path
//! as the seed and holds its lock. Before each pass under `enforce` the
//! daemon asks the operator's own CLI to refresh a login that is due
//! (`login_refresh`, hub #6928).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use rsi_common::types::SessionStatus;
use rsi_common::worker_fs_isolation::{
    LaunchRefusal, REASON_LOGIN_EXPIRING, REASON_LOGIN_REFRESH_FAILED, WorkerFsIsolationMode,
};
use rsid_leaf::worker_fs_isolation::state;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agy_home::{self, run_agy_login_refresh_loop};
use super::claude_config::{self, Login, Master, Refreshed, SCRATCH_NAME, SEEDED_MARKER, fs};
use super::codex_home;
use super::codex_login_refresh::run_codex_login_refresh_loop;
use super::login_refresh::LoginRefresher;
use crate::store::Store;

/// How often the sweep runs while the mode is not `off`.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Shortens the interval. A longer one is refused: the refresh of a due login
/// counts on a pass at least this often.
const SWEEP_INTERVAL_ENV: &str = "SEED_LOGIN_SWEEP_INTERVAL_SECS";

/// The interval the daemon sweeps at: [`SWEEP_INTERVAL`], unless the
/// environment names a shorter one.
///
/// # Errors
/// A value that is not a whole number of seconds from 1 to the default.
pub fn sweep_interval() -> Result<Duration, String> {
    let value = rsi_common::identity::env_nonempty(SWEEP_INTERVAL_ENV).ok();
    parse_sweep_interval(value.as_deref())
}

fn parse_sweep_interval(value: Option<&str>) -> Result<Duration, String> {
    let Some(value) = value else {
        return Ok(SWEEP_INTERVAL);
    };
    let longest = SWEEP_INTERVAL.as_secs();
    value
        .parse()
        .ok()
        .filter(|secs| (1..=longest).contains(secs))
        .map(Duration::from_secs)
        .ok_or_else(|| {
            format!("{SWEEP_INTERVAL_ENV} must be a whole number of seconds from 1 to {longest}, not `{value}`")
        })
}

/// Consecutive passes that must find the operator's login unusable before
/// live copies are withdrawn (hub #6933 item 1). One failed read may be the
/// operator's CLI replacing its file.
pub const WITHDRAW_AFTER_FAILED_PASSES: u32 = 2;

/// What one sweep did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginCopySweep {
    /// Copies removed (terminal sessions, mode not `enforce`, or no Claude
    /// account login to share, hub #7017).
    pub removed: u64,
    /// Live copies replaced with the operator's current login.
    pub refreshed: u64,
    /// Live copies written again where the seed left its marker.
    pub recreated: u64,
    /// Live copies kept because they hold a later token than the login read.
    pub kept_newer: u64,
    /// Live copies withdrawn because the operator's login is unusable.
    pub expired: u64,
    /// Live copies kept through a failed pass below the threshold.
    pub held: u64,
    /// Roots whose copy could not be reached (a planted symlink, I/O).
    pub errors: u64,
    /// Consecutive passes (this one included) that found the operator's
    /// login unusable under `enforce`; 0 when it is usable, when there is no
    /// Claude account login at all (hub #7017), or the mode is not
    /// `enforce`.
    pub failed_passes: u32,
}

/// True for a status whose provider may still be running a turn.
fn live(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

/// One sweep over `owners` (`Store::list_live_sandbox_owners`) with the
/// operator login `master` at `now_ms`, after `failed_before` consecutive
/// passes that found the login unusable. Pure apart from the sandbox files.
pub(crate) fn sweep_with(
    mode: WorkerFsIsolationMode,
    owners: &[(Uuid, SessionStatus, PathBuf)],
    master: Option<&Master>,
    now_ms: i64,
    failed_before: u32,
) -> LoginCopySweep {
    let mut roots: BTreeMap<&PathBuf, bool> = BTreeMap::new();
    for (_, status, root) in owners {
        *roots.entry(root).or_default() |= live(*status);
    }
    let enforce = mode == WorkerFsIsolationMode::Enforce;
    // The operator's login as live copies should hold it: `Some` while its
    // token is unexpired, `None` when this pass has none to share.
    let mut no_account = false;
    let usable = if enforce {
        match master.map(Master::login) {
            Some(Ok(Login::Access {
                bytes,
                expires_at_ms,
            })) if expires_at_ms > now_ms => Some((bytes, expires_at_ms)),
            // hub #7017: no Claude account login (an API-key operator, one
            // logged out, no resolvable config) is a settled state, not a
            // failed read: there is nothing to share and nothing to wait for.
            None | Some(Ok(Login::Absent)) => {
                no_account = true;
                None
            }
            _ => None,
        }
    } else {
        None
    };
    let mut report = LoginCopySweep {
        failed_passes: if enforce && usable.is_none() && !no_account {
            failed_before.saturating_add(1)
        } else {
            0
        },
        ..LoginCopySweep::default()
    };
    let withdraw_all = report.failed_passes >= WITHDRAW_AFTER_FAILED_PASSES;
    for (root, any_live) in roots {
        let _guard = claude_config::login_copy_lock();
        let keep = enforce && (any_live || claude_config::seeded_recently(root));
        let outcome = if !keep {
            claude_config::remove_login_locked(root).map(|removed| {
                report.removed += u64::from(removed);
            })
        } else if no_account {
            // The copy goes; the seed marker stays, so a later account
            // login reaches this live sandbox without a relaunch.
            claude_config::withdraw_login(root).map(|removed| {
                report.removed += u64::from(removed);
            })
        } else if let Some((bytes, expires_at_ms)) = &usable {
            claude_config::refresh_login(root, bytes, *expires_at_ms).map(|done| match done {
                Refreshed::Replaced => report.refreshed += 1,
                Refreshed::Recreated => report.recreated += 1,
                Refreshed::KeptNewer => report.kept_newer += 1,
                Refreshed::Unchanged | Refreshed::NotSeeded => {}
            })
        } else {
            let withdraw = if withdraw_all {
                Ok(true)
            } else {
                claude_config::hold_copy(root, now_ms).map(|held| !held)
            };
            withdraw.and_then(|withdraw| {
                if withdraw {
                    claude_config::withdraw_login(root).map(|removed| {
                        report.expired += u64::from(removed);
                    })
                } else {
                    report.held += 1;
                    Ok(())
                }
            })
        };
        if let Err(detail) = outcome {
            report.errors += 1;
            tracing::warn!(root = %root.display(), %detail, "worker_fs_isolation could not reach a sandbox login copy");
        }
    }
    report
}

/// Consecutive failed passes of the daemon's sweep.
static FAILED_PASSES: AtomicU32 = AtomicU32::new(0);

/// One sweep with this host's operator login, recording the expired-login
/// condition when it withdrew a live copy for that reason.
#[must_use]
pub fn sweep_login_copies(
    mode: WorkerFsIsolationMode,
    owners: &[(Uuid, SessionStatus, PathBuf)],
) -> LoginCopySweep {
    let master = operator_master();
    let report = sweep_with(
        mode,
        owners,
        master.as_ref(),
        claude_config::now_ms(),
        FAILED_PASSES.load(Ordering::Relaxed),
    );
    FAILED_PASSES.store(report.failed_passes, Ordering::Relaxed);
    record_conditions(mode, &report);
    let mut roots: BTreeMap<&PathBuf, bool> = BTreeMap::new();
    for (_, status, root) in owners {
        *roots.entry(root).or_default() |= live(*status);
    }
    // The launch home of a finished sandbox may hold a login of its own.
    let turns = codex_turns();
    for (root, any_live) in &roots {
        let _guard = claude_config::login_copy_lock();
        if mode == WorkerFsIsolationMode::Enforce
            && (*any_live || claude_config::seeded_recently(root))
        {
            continue;
        }
        if let Err(detail) = codex_home::remove_launch_logins(&turns, root) {
            tracing::warn!(root = %root.display(), %detail, "worker_fs_isolation could not reach a Codex launch home");
        }
    }
    let now = chrono::Utc::now();
    let codex = super::codex_home::sweep_with(
        mode,
        &roots,
        super::anchors()
            .map(|anchors| {
                super::codex_home::operator_home(
                    &anchors.home,
                    rsi_common::identity::env_var_os("CODEX_HOME").map(PathBuf::from),
                )
            })
            .as_deref(),
        now.timestamp_millis(),
        &now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
    );
    if codex != super::CodexLoginSweep::default() {
        tracing::info!(?codex, "worker_fs_isolation Codex login-copy sweep");
    }
    let agy = super::agy_home::sweep_with(
        mode,
        &roots,
        super::anchors()
            .map(|anchors| super::agy_home::operator_cli_dir(&anchors.home))
            .as_deref(),
        now.timestamp_millis(),
    );
    if agy != super::agy_home::AgyLoginSweep::default() {
        tracing::info!(?agy, "worker_fs_isolation Antigravity login-copy sweep");
    }
    // Only a pass that changed or kept something is logged: a login that
    // stays unusable adds no line per pass (hub #7017).
    if (LoginCopySweep {
        failed_passes: 0,
        ..report.clone()
    }) != LoginCopySweep::default()
    {
        tracing::info!(?report, "worker_fs_isolation login-copy sweep");
    }
    report
}

/// The login conditions a sweep holds or clears (hub #7013): it records
/// `worker_fs_isolation_login_expiring` when it withdrew live copies, and
/// clears it on a pass under `enforce` that read a usable login or found no
/// Claude account login. Leaving `enforce` clears both login conditions:
/// no fenced launch depends on the operator's login then.
fn record_conditions(mode: WorkerFsIsolationMode, report: &LoginCopySweep) {
    if mode != WorkerFsIsolationMode::Enforce {
        state::clear_login_condition(REASON_LOGIN_EXPIRING);
        state::clear_login_condition(REASON_LOGIN_REFRESH_FAILED);
        return;
    }
    if report.failed_passes == 0 {
        if state::clear_provider_login_condition("Claude", REASON_LOGIN_EXPIRING) {
            tracing::info!("worker_fs_isolation: the operator's Claude login is usable again");
        }
        return;
    }
    if report.expired > 0 {
        let detail = format!(
            "the operator's Claude login expired or stayed unusable for {} consecutive passes; the access-only copies of {} live fenced sandboxes were withdrawn and their turns fail authentication until the operator's login is usable again, when the sweep restores them (run claude on the host if the daemon's refresh cannot)",
            report.failed_passes, report.expired
        );
        tracing::warn!(%detail, "worker_fs_isolation login copies expired");
        state::record_login_condition(LaunchRefusal {
            at: super::now_rfc3339(),
            provider: "Claude".into(),
            code: REASON_LOGIN_EXPIRING.into(),
            detail,
        });
    } else if report.held > 0 {
        tracing::warn!(
            failed_passes = report.failed_passes,
            held = report.held,
            "worker_fs_isolation could not read a usable operator login; live login copies kept for this pass"
        );
    }
}

/// The operator's Claude config as the daemon resolves it.
fn operator_master() -> Option<Master> {
    super::anchors().map(|anchors| {
        Master::resolve(
            &anchors.home,
            rsi_common::identity::env_var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from),
        )
    })
}

/// Where the Codex launch homes are.
fn codex_turns() -> Vec<PathBuf> {
    super::anchors().map_or_else(Vec::new, |anchors| {
        super::codex_turns(&anchors).into_iter().flatten().collect()
    })
}

/// Remove every login copy of the sandbox `base/<id>`, whichever provider it
/// was seeded for, with the seed markers: for a session whose provider has
/// stopped. `base` is trusted and nothing below it follows a link.
///
/// # Errors
/// A symlink in place of a directory, or an I/O error. Every copy is still
/// tried.
pub fn remove_session_logins(base: &Path, id: Uuid) -> Result<(), String> {
    remove_session_logins_in(&codex_turns(), base, id)
}

fn remove_session_logins_in(turns: &[PathBuf], base: &Path, id: Uuid) -> Result<(), String> {
    let session = id.to_string();
    let _guard = claude_config::login_copy_lock();
    let mut removed = codex_home::remove_launch_logins(turns, &base.join(&session));
    let agy = [agy_home::DIR_NAME, agy_home::GEMINI_DIR, agy_home::CLI_DIR];
    for (dirs, copy) in [
        (&[claude_config::DIR_NAME][..], claude_config::CREDENTIALS),
        (&[codex_home::DIR_NAME][..], codex_home::AUTH),
        (&agy[..], agy_home::TOKEN),
    ] {
        let names = [&[session.as_str(), SCRATCH_NAME], dirs].concat();
        let tried = fs::open_existing(base, &names).and_then(|dir| {
            if let Some(dir) = dir {
                dir.remove(copy)?;
                dir.remove(SEEDED_MARKER)?;
            }
            Ok(())
        });
        removed = removed.and(tried);
    }
    removed
}

/// Put the operator's current Claude login into the copy of the sandbox at
/// `root` now, not at the next sweep. `Ok(false)` when there is nothing to
/// give it: no copy was seeded there, or the operator holds no usable login.
///
/// # Errors
/// A symlink in place of a directory, or an I/O error.
pub fn renew_claude_login_copy(root: &Path) -> Result<bool, String> {
    renew_copy_from(operator_master().as_ref(), root, claude_config::now_ms())
}

fn renew_copy_from(master: Option<&Master>, root: &Path, now_ms: i64) -> Result<bool, String> {
    let Some(Ok(Login::Access {
        bytes,
        expires_at_ms,
    })) = master.map(Master::login)
    else {
        return Ok(false);
    };
    if expires_at_ms <= now_ms {
        return Ok(false);
    }
    let _guard = claude_config::login_copy_lock();
    Ok(claude_config::refresh_login(root, &bytes, expires_at_ms)? != Refreshed::NotSeeded)
}

/// The daemon's loop, until `stop`: one sweep at start, then one every `every`
/// while the mode is not `off` (plus the pass that first sees `off`). Under
/// `enforce` each pass first lets the refresher run the operator's CLI when
/// the login is due (hub #6928); no other mode ever starts it. The Codex and
/// Antigravity refresh loops run with it.
pub async fn run_login_copy_loop(
    store: Arc<rsid_core::store_lock::Mutex<Store>>,
    every: Duration,
    stop: CancellationToken,
) {
    let mut refreshers = tokio::task::JoinSet::new();
    refreshers.spawn(run_codex_login_refresh_loop());
    refreshers.spawn(run_agy_login_refresh_loop());
    let refresher = LoginRefresher::for_this_host();
    let mut last: Option<WorkerFsIsolationMode> = None;
    let mut manager_cursor: Option<Uuid> = None;
    loop {
        let mode = super::mode();
        if mode == WorkerFsIsolationMode::Enforce
            && let Some(master) = operator_master()
        {
            // Dropping the run stops the operator's CLI: a stop does not wait for it.
            tokio::select! {
                () = stop.cancelled() => break,
                _ = refresher.tick(&master) => {}
            }
        }
        if mode != WorkerFsIsolationMode::Off || last != Some(WorkerFsIsolationMode::Off) {
            let owners = {
                let store = store.lock().await;
                store
                    .list_live_sandbox_owners()
                    .map(|owners| (owners, store.load_active_session_ids()))
            };
            match owners {
                Ok((mut owners, active)) => {
                    let store = Arc::clone(&store);
                    let cursor_in = manager_cursor;
                    if let Ok(cursor_out) = tokio::task::spawn_blocking(move || {
                        let mut cursor = cursor_in;
                        let active = match active {
                            Ok(ids) => Some(ids.into_iter().collect::<std::collections::HashSet<_>>()),
                            Err(error) => {
                                tracing::warn!(%error, "cannot list the daemon's active sessions");
                                None
                            }
                        };
                        if let (Some(anchors), Some(active)) = (super::anchors(), &active) {
                            if let Err(error) = super::manager::append_owners(
                                &anchors.sandbox_base,
                                active.iter().copied().collect(),
                                &mut owners,
                            ) {
                                tracing::warn!(%error, "cannot list manager scratch directories");
                            }
                            // #9035: the filesystem scan waits for no store lock, and only the retire decisions read the store.
                            let candidates = super::manager::manager_roots(
                                &anchors.sandbox_base,
                                cursor,
                                super::MANAGER_SCRATCH_SCAN_PER_PASS,
                            );
                            let retired = match candidates {
                                Ok(candidates) if !candidates.is_empty() => {
                                    let store = store.blocking_lock();
                                    super::manager::retired_roots(
                                        &store,
                                        &candidates,
                                        active,
                                        super::MANAGER_SCRATCH_RECLAIM_PER_PASS,
                                        &mut cursor,
                                    )
                                }
                                Ok(_) => {
                                    cursor = None;
                                    Ok(Vec::new())
                                }
                                Err(error) => Err(error),
                            };
                            match retired {
                                Ok(retired) if !retired.is_empty() => {
                                    let report = super::manager::reclaim_roots(
                                        &anchors.sandbox_base,
                                        &retired,
                                    );
                                    if report != super::ManagerScratchReclaim::default() {
                                        tracing::info!(?report, "retired manager scratch reclaim");
                                    }
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    tracing::warn!(%error, "cannot reclaim retired manager scratch roots");
                                }
                            }
                        }
                        let _ = sweep_login_copies(mode, &owners);
                        cursor
                    })
                    .await
                    {
                        manager_cursor = cursor_out;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "worker_fs_isolation login-copy sweep could not list sandboxes");
                }
            }
        }
        last = Some(mode);
        tokio::select! {
            () = stop.cancelled() => break,
            () = tokio::time::sleep(every) => {}
        }
    }
    refreshers.shutdown().await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;

    fn login(access: &str, expires: i64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"synthetic-refresh","expiresAt":{expires}}}}}"#
        )
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        master: Master,
        live: PathBuf,
        done: PathBuf,
    }

    /// Two seeded sandboxes (one with a live session, one whose sessions
    /// are terminal) and a valid operator login.
    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(
            home.join(".claude/.credentials.json"),
            login("a1", NOW + 8 * 3600 * 1000),
        )
        .unwrap();
        let master = Master::resolve(&home, None);
        let (live, done) = (root.join("sandboxes/live"), root.join("sandboxes/done"));
        for sandbox in [&live, &done] {
            std::fs::create_dir_all(sandbox.join(claude_config::SCRATCH_NAME)).unwrap();
            claude_config::seed_for_launch(
                &master,
                &sandbox
                    .join(claude_config::SCRATCH_NAME)
                    .join(claude_config::DIR_NAME),
                None,
                None,
                NOW,
                true,
            )
            .unwrap();
        }
        Fixture {
            _dir: dir,
            master,
            live,
            done,
        }
    }

    fn copy(sandbox: &std::path::Path) -> PathBuf {
        sandbox
            .join(claude_config::SCRATCH_NAME)
            .join(claude_config::DIR_NAME)
            .join(claude_config::CREDENTIALS)
    }

    fn owners(fx: &Fixture) -> Vec<(Uuid, SessionStatus, PathBuf)> {
        vec![
            (Uuid::new_v4(), SessionStatus::Running, fx.live.clone()),
            (Uuid::new_v4(), SessionStatus::Completed, fx.live.clone()),
            (Uuid::new_v4(), SessionStatus::Completed, fx.done.clone()),
            (Uuid::new_v4(), SessionStatus::Failed, fx.done.clone()),
        ]
    }

    fn access_token(path: &std::path::Path) -> String {
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        value["claudeAiOauth"]["accessToken"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn write_operator(fx: &Fixture, contents: &str) {
        std::fs::write(fx.master.dir.join(claude_config::CREDENTIALS), contents).unwrap();
    }

    fn enforce(fx: &Fixture, failed_before: u32) -> LoginCopySweep {
        sweep_with(
            WorkerFsIsolationMode::Enforce,
            &owners(fx),
            Some(&fx.master),
            NOW,
            failed_before,
        )
    }

    /// Under `enforce` a terminal sandbox loses its copy (once its seed is
    /// older than the grace) and a live one keeps it, refreshed to the
    /// operator's newer login without a refresh token.
    #[test]
    fn enforce_removes_terminal_copies_and_refreshes_live_ones() {
        let fx = fixture();
        // Both roots were just seeded: the grace keeps them.
        let report = enforce(&fx, 0);
        assert_eq!(report, LoginCopySweep::default());
        assert!(copy(&fx.done).is_file());
        // Past the grace (a root that was never seeded by this process).
        let other = fx.done.with_file_name("other");
        std::fs::create_dir_all(
            other
                .join(claude_config::SCRATCH_NAME)
                .join(claude_config::DIR_NAME),
        )
        .unwrap();
        std::fs::write(copy(&other), login("old", NOW)).unwrap();
        write_operator(&fx, &login("a2", NOW + 9 * 3600 * 1000));
        let mut rows = owners(&fx);
        rows.push((Uuid::new_v4(), SessionStatus::Archived, other.clone()));
        let report = sweep_with(
            WorkerFsIsolationMode::Enforce,
            &rows,
            Some(&fx.master),
            NOW,
            0,
        );
        assert_eq!(report.removed, 1);
        assert_eq!(report.errors, 0);
        assert!(
            other
                .join(claude_config::SCRATCH_NAME)
                .join(claude_config::DIR_NAME)
                .is_dir()
        );
        assert_eq!(
            std::fs::read_dir(
                other
                    .join(claude_config::SCRATCH_NAME)
                    .join(claude_config::DIR_NAME)
            )
            .unwrap()
            .count(),
            0
        );
        assert_eq!(access_token(&copy(&fx.live)), "a2");
        let live: serde_json::Value =
            serde_json::from_slice(&std::fs::read(copy(&fx.live)).unwrap()).unwrap();
        assert_eq!(
            live["claudeAiOauth"].as_object().unwrap().len(),
            2,
            "accessToken and expiresAt only"
        );
    }

    /// The mode leaving `enforce` removes every copy, live or not, and its
    /// seed marker, so a later enforce pass never recreates it.
    #[test]
    fn leaving_enforce_removes_every_copy() {
        let fx = fixture();
        for mode in [WorkerFsIsolationMode::Probe, WorkerFsIsolationMode::Off] {
            let report = sweep_with(mode, &owners(&fx), Some(&fx.master), NOW, 1);
            assert_eq!(report.errors, 0);
            assert_eq!(report.failed_passes, 0);
            assert!(!copy(&fx.live).exists() && !copy(&fx.done).exists());
        }
        // Only the login goes; the CLI state stays for the next launch.
        assert!(
            fx.live
                .join(claude_config::SCRATCH_NAME)
                .join(claude_config::DIR_NAME)
                .join(".claude.json")
                .is_file()
        );
        let report = enforce(&fx, 0);
        assert_eq!(report.recreated, 0);
        assert!(!copy(&fx.live).exists());
    }

    /// Hub #6933 item 1 (invariant 4): one pass that cannot read a usable
    /// operator login (a parse error, a partial write, a missing file, no
    /// token, an expired token) withdraws no live copy whose own token is
    /// still valid; the second consecutive one does.
    #[test]
    fn one_failed_read_keeps_live_copies_and_the_second_withdraws_them() {
        let partial = login("a1", NOW + 8 * 3600 * 1000);
        let partial = &partial[..partial.len() / 2];
        let cases: [Option<&str>; 5] = [
            Some("not json"),
            Some(partial),
            Some(""),
            None,
            Some(r#"{"claudeAiOauth":{"expiresAt":99999999999}}"#),
        ];
        for case in cases {
            let fx = fixture();
            match case {
                Some(contents) => write_operator(&fx, contents),
                None => {
                    std::fs::remove_file(fx.master.dir.join(claude_config::CREDENTIALS)).unwrap()
                }
            }
            let first = enforce(&fx, 0);
            assert_eq!(first.failed_passes, 1, "{case:?}");
            assert_eq!(first.expired, 0, "{case:?}");
            assert_eq!(first.held, 2, "{case:?}");
            assert_eq!(access_token(&copy(&fx.live)), "a1", "{case:?}");
            let second = enforce(&fx, first.failed_passes);
            assert_eq!(second.failed_passes, 2, "{case:?}");
            assert_eq!(second.expired, 2, "both roots are inside the seed grace");
            assert!(!copy(&fx.live).exists(), "{case:?}");
        }
        // An expired operator token is a failed pass like the others.
        let fx = fixture();
        write_operator(&fx, &login("a1", NOW - 1));
        assert_eq!(enforce(&fx, 0).expired, 0);
        assert!(copy(&fx.live).is_file());
        assert_eq!(enforce(&fx, 1).expired, 2);
    }

    /// A copy whose own `expiresAt` has passed is withdrawn on the first
    /// failed pass: keeping it buys nothing.
    #[test]
    fn a_copy_past_its_own_expiry_is_withdrawn_at_once() {
        let fx = fixture();
        std::fs::write(copy(&fx.live), login("a0", NOW)).unwrap();
        write_operator(&fx, "not json");
        let report = enforce(&fx, 0);
        assert_eq!((report.expired, report.held), (1, 1));
        assert!(!copy(&fx.live).exists());
        assert!(copy(&fx.done).is_file());
    }

    /// Hub #6933 item 1 (invariant 6): once the operator's login is usable
    /// again the sweep recreates the withdrawn copy of a live root seeded
    /// under enforce (access-only) and resets the failure count; a live
    /// root the seed never marked gets no copy.
    #[test]
    fn a_healed_operator_login_recreates_withdrawn_live_copies() {
        let fx = fixture();
        write_operator(&fx, "{");
        assert_eq!(enforce(&fx, 1).expired, 2);
        let unmarked = fx.live.with_file_name("unmarked");
        std::fs::create_dir_all(
            unmarked
                .join(claude_config::SCRATCH_NAME)
                .join(claude_config::DIR_NAME),
        )
        .unwrap();
        write_operator(&fx, &login("a3", NOW + 8 * 3600 * 1000));
        let mut rows = owners(&fx);
        rows.push((Uuid::new_v4(), SessionStatus::Running, unmarked.clone()));
        let report = sweep_with(
            WorkerFsIsolationMode::Enforce,
            &rows,
            Some(&fx.master),
            NOW,
            2,
        );
        assert_eq!(report.failed_passes, 0);
        assert_eq!(report.recreated, 2, "both roots are inside the seed grace");
        assert_eq!(access_token(&copy(&fx.live)), "a3");
        let live: serde_json::Value =
            serde_json::from_slice(&std::fs::read(copy(&fx.live)).unwrap()).unwrap();
        assert!(live["claudeAiOauth"].get("refreshToken").is_none());
        assert!(!copy(&unmarked).exists());
    }

    /// Hub #7017 item 1: no Claude account login (a credentials file without
    /// `claudeAiOauth`, or no resolvable operator config) is settled, not a
    /// failed pass: the copies go at once, `failed_passes` stays 0 however
    /// long it lasts, and once they are gone a pass reports the default
    /// sweep. A later account login reaches the live sandbox again.
    #[test]
    fn no_claude_account_login_is_a_settled_state() {
        let fx = fixture();
        write_operator(&fx, r#"{"mcpOAuth":{"srv":{"accessToken":"m"}}}"#);
        let first = enforce(&fx, 0);
        assert_eq!(
            first,
            LoginCopySweep {
                removed: 2,
                ..LoginCopySweep::default()
            },
            "both roots are inside the seed grace"
        );
        assert!(!copy(&fx.live).exists() && !copy(&fx.done).exists());
        for failed_before in [0, 1, 7] {
            assert_eq!(enforce(&fx, failed_before), LoginCopySweep::default());
        }
        // No resolvable operator config is the same settled state.
        let report = sweep_with(WorkerFsIsolationMode::Enforce, &owners(&fx), None, NOW, 3);
        assert_eq!(report, LoginCopySweep::default());
        // The operator logs in to an account: the marked live roots heal.
        write_operator(&fx, &login("a4", NOW + 8 * 3600 * 1000));
        let report = enforce(&fx, 0);
        assert_eq!(report.recreated, 2);
        assert_eq!(access_token(&copy(&fx.live)), "a4");
    }

    /// Hub #6933 item 2 (invariant 5): a pass holding an older operator
    /// login than a live copy keeps the copy.
    #[test]
    fn a_sweep_never_writes_an_older_token_over_a_newer_copy() {
        let fx = fixture();
        let Ok(Login::Access { bytes: newer, .. }) =
            claude_config::access_only(Some(login("newer", NOW + 9 * 3600 * 1000).as_bytes()))
        else {
            panic!("access-only login expected");
        };
        std::fs::write(copy(&fx.live), &newer).unwrap();
        let report = enforce(&fx, 0);
        assert_eq!(report.kept_newer, 1);
        assert_eq!(access_token(&copy(&fx.live)), "newer");
    }

    #[test]
    fn a_newer_copy_holding_a_refresh_token_is_replaced_not_kept() {
        let fx = fixture();
        std::fs::write(copy(&fx.live), login("newer", NOW + 9 * 3600 * 1000)).unwrap();
        let report = enforce(&fx, 0);
        assert_eq!(report.refreshed, 1, "{report:?}");
        let held: serde_json::Value =
            serde_json::from_slice(&std::fs::read(copy(&fx.live)).unwrap()).unwrap();
        assert_eq!(held["claudeAiOauth"].get("refreshToken"), None);
    }

    #[test]
    fn an_unusable_operator_login_never_leaves_a_held_copy_with_a_refresh_token() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture();
        std::fs::remove_file(fx.master.dir.join(claude_config::CREDENTIALS)).unwrap();
        let held = copy(&fx.live);
        std::fs::write(&held, login("retained", NOW + 9 * 3600 * 1000)).unwrap();
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o644)).unwrap();
        let report = enforce(&fx, 0);
        assert_eq!((report.held, report.expired), (2, 0), "{report:?}");
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&held).unwrap()).unwrap();
        assert_eq!(value["claudeAiOauth"]["accessToken"], "retained");
        assert_eq!(value["claudeAiOauth"].get("refreshToken"), None);
        let mode = std::fs::metadata(&held).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn the_sweep_interval_is_whole_seconds_up_to_the_default() {
        assert_eq!(parse_sweep_interval(None), Ok(SWEEP_INTERVAL));
        assert_eq!(parse_sweep_interval(Some("1")), Ok(Duration::from_secs(1)));
        assert_eq!(parse_sweep_interval(Some("60")), Ok(SWEEP_INTERVAL));
        for refused in ["0", "61", "-1", "1.5", "soon", " 5"] {
            let detail = parse_sweep_interval(Some(refused)).unwrap_err();
            assert!(detail.contains(SWEEP_INTERVAL_ENV), "{refused}: {detail}");
        }
    }

    #[test]
    fn a_copy_is_renewed_on_demand_only_from_a_usable_login() {
        let fx = fixture();
        write_operator(&fx, &login("a2", NOW + 9 * 3600 * 1000));
        let renew = |master| renew_copy_from(master, &fx.live, NOW);
        assert_eq!(renew(Some(&fx.master)), Ok(true));
        let held = std::fs::read_to_string(copy(&fx.live)).unwrap();
        assert!(!held.contains("synthetic-refresh"), "{held}");
        write_operator(&fx, &login("a3", NOW));
        assert_eq!(renew(Some(&fx.master)), Ok(false));
        assert_eq!(renew(None), Ok(false));
        assert_eq!(access_token(&copy(&fx.live)), "a2");
    }

    #[test]
    fn a_finished_session_loses_the_copy_of_every_provider() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (base, turns, id) = (root.join("sandboxes"), root.join("turns"), Uuid::new_v4());
        let scratch = base.join(id.to_string()).join(SCRATCH_NAME);
        let codex = scratch.join(codex_home::DIR_NAME);
        let copies = [
            scratch
                .join(claude_config::DIR_NAME)
                .join(claude_config::CREDENTIALS),
            codex.join(codex_home::AUTH),
            scratch
                .join(agy_home::DIR_NAME)
                .join(agy_home::GEMINI_DIR)
                .join(agy_home::CLI_DIR)
                .join(agy_home::TOKEN),
            // Codex may replace the link there with a file of its own.
            codex_home::launch_home_path(&turns, &codex, false).join(codex_home::AUTH),
            codex_home::launch_home_path(&turns, &codex, true).join(codex_home::AUTH),
        ];
        for copy in &copies {
            std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
            std::fs::write(copy, "synthetic").unwrap();
        }
        remove_session_logins_in(std::slice::from_ref(&turns), &base, id).unwrap();
        for copy in &copies {
            assert!(!copy.exists(), "{}", copy.display());
        }
        remove_session_logins_in(&[turns], &base, id).unwrap();
    }
}
