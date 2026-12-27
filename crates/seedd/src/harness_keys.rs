use std::path::Path;
use std::sync::Arc;

use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use rsid_core::error::{DaemonError, Result};
use rsid_providers::harness_loop::{RouteRefusal, keys};
use serde::Deserialize;
use serde_json::Value;

use crate::{daemon::Daemon, launch::refusal};

pub const METHODS: &[&str] = &[
    "GetHarnessKeys",
    rsi_common::harness_keys::SET_METHOD,
    "ClearHarnessKey",
];

/// How many running starts a refusal names before it counts the rest.
const NAMED: usize = 4;

#[derive(Deserialize)]
struct Frame<T> {
    params: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Set {
    route: String,
    key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clear {
    route: String,
}

fn invalid() -> DaemonError {
    // Never return serde's rendering of an invalid field or value.
    refusal("harness_key_invalid", "invalid Harness key request")
}

/// A daemon with a stored key runs nothing unfenced; this refuses a start or a
/// mode change that would, and says both ways out.
pub fn check_mode(home: &Path, mode: WorkerFsIsolationMode) -> Result<()> {
    if mode == WorkerFsIsolationMode::Enforce
        || !keys::any_set().map_err(RouteRefusal::into_daemon_error)?
    {
        return Ok(());
    }
    let store = keys::store_path().map_err(RouteRefusal::into_daemon_error)?;
    Err(refusal(
        "harness_fence_required",
        format!(
            "a Harness key is stored in {store}, so worker_fs_isolation must be enforce, not {mode}. \
             Either set isolation to enforce (in a running Seed's settings; if seedd will not start: \
             sqlite3 '{database}' \"DELETE FROM daemon_settings WHERE key='worker_fs_isolation'\"), \
             or remove the key: rm '{store}'",
            store = store.display(),
            mode = mode.as_str(),
            database = home.join(rsi_common::identity::DB_FILENAME).display(),
        ),
    ))
}

/// Refuse while anything this home started unfenced may still run. The caller
/// holds the spawn gate, so nothing starts while this decides.
async fn require_all_fenced(daemon: &Arc<Daemon>) -> Result<()> {
    if daemon.runtime.worker_fs_isolation() != WorkerFsIsolationMode::Enforce {
        return Err(refusal(
            "harness_fence_required",
            "a key is stored only with worker_fs_isolation enforce; set it first",
        ));
    }
    let sessions = daemon.read(|store| store.load_sessions()).await?;
    let mut running: Vec<String> = daemon
        .sandboxes
        .unfenced_live(&sessions)
        .into_iter()
        .chain(
            daemon
                .preserved_startup_sessions()
                .into_iter()
                .map(|preserved| preserved.session_id),
        )
        .map(|id| format!("session {id}"))
        .collect();
    running.extend(crate::unfenced::running(&daemon.home)?);
    running.sort();
    running.dedup();
    if running.is_empty() {
        return Ok(());
    }
    let more = running.len().saturating_sub(NAMED);
    running.truncate(NAMED);
    let more = if more == 0 {
        String::new()
    } else {
        format!(" and {more} more")
    };
    Err(refusal(
        "harness_fence_required",
        format!(
            "unfenced work may still run: {}{more}. Stop it or let it end, then set the key",
            running.join(", ")
        ),
    ))
}

pub async fn handle(daemon: &Arc<Daemon>, method: &str, frame: &str) -> Result<Value> {
    // The same gate serializes key changes, fence configuration and provider starts.
    let _gate = daemon.sandboxes.hold_spawns().await;
    match method {
        rsi_common::harness_keys::SET_METHOD => {
            let Set { route, key } = serde_json::from_str::<Frame<Set>>(frame)
                .map_err(|_| invalid())?
                .params;
            require_all_fenced(daemon).await?;
            keys::update(&route, Some(key)).map_err(RouteRefusal::into_daemon_error)?;
            daemon.notify_config_updated();
        }
        "ClearHarnessKey" => {
            let Clear { route } = serde_json::from_str::<Frame<Clear>>(frame)
                .map_err(|_| invalid())?
                .params;
            keys::update(&route, None).map_err(RouteRefusal::into_daemon_error)?;
            daemon.notify_config_updated();
        }
        "GetHarnessKeys" => (),
        _ => return Err(invalid()),
    }
    Ok(serde_json::to_value(
        keys::status().map_err(RouteRefusal::into_daemon_error)?,
    )?)
}
