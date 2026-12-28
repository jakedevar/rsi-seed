//! #9520 outcome 2: the terminal's start-up calls, each answered in the type
//! its client reads (`crates/rsi-tui-base/src/client.rs` at 2b93d4dd53; the
//! line is named at each handler). Real state where the seed has it; where
//! the subsystem behind a field has left, the type's empty value, never an
//! invented number.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rsi_common::agent_daemon_info::{DaemonDiskFreeV1, DaemonInfoV1, DaemonLoadV1};
use rsi_common::manager_daemon_settings::SettingProvenanceV1;
use rsi_common::rpc::{
    DaemonCapabilities, GetEfficiencyMetricsParams, GetModelControlStatusParams,
    GetUsageStatsParams, HealthStatusResponse,
};
use rsi_common::sandbox_storage::{
    SANDBOX_BUILD_CACHE_REPORT_VERSION, SandboxBuildCacheReclaimConfig,
    SandboxBuildCacheReclaimReport, SandboxBuildCacheReclaimStopReason, SandboxFilesystemStats,
};
use rsi_common::target_pool::TargetPoolStatus;
use rsid_core::error::{DaemonError, Result};
use rsid_store::config::RuntimeConfig;
use rsid_store_dag::prelude::{EfficiencyMetricsStore, UsageStore};
use serde_json::{Value, json};

use crate::daemon::{BUILD_SHA, Daemon};

fn invalid(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::InvalidParam(format!("Invalid params: {error}"))
}

/// Params of a call that may send none: `null` reads as the default.
fn params_or_default<T: serde::de::DeserializeOwned + Default>(params: &Value) -> Result<T> {
    if params.is_null() {
        Ok(T::default())
    } else {
        serde_json::from_value(params.clone()).map_err(invalid)
    }
}

/// The fence as it really is: the configured mode, the state, the kernel
/// ABI, the last canary, confined and refused launches and the residuals.
/// `HealthStatusResponse` and `DaemonInfoV1` have no field for it, so it rides
/// on both answers as one extra key, which their readers ignore.
fn fence_status() -> Value {
    serde_json::to_value(rsid_providers::worker_isolation::status()).unwrap_or(Value::Null)
}

/// `GetDaemonCapabilities` -> `DaemonCapabilities` (client.rs:3682). Only
/// what is served: incremental and batched conversation reads and the health
/// read, plus the dedicated push stream.
pub fn capabilities() -> Result<Value> {
    Ok(serde_json::to_value(DaemonCapabilities {
        version: env!("CARGO_PKG_VERSION").to_string(),
        served_methods: Some(crate::live::served_methods()),
        incremental_polling: true,
        batch_fetch: true,
        health_status: true,
        push_notifications: true,
        satellite_session_read: false,
        memory_search: false,
        workflows: false,
        stall_detection: false,
        workspace_safety: false,
        retry_management: false,
        app_server_protocol: false,
        lifecycle_hooks: false,
        tool_permissions: false,
        context_offload: false,
        scheduler: false,
        sandbox: false,
    })?)
}

fn free_bytes(path: &std::path::Path) -> Option<u64> {
    let stats = nix::sys::statvfs::statvfs(path).ok()?;
    Some(u64::from(stats.blocks_available()).saturating_mul(u64::from(stats.fragment_size())))
}

#[cfg(target_os = "linux")]
fn load_average() -> Option<DaemonLoadV1> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    let mut fields = text.split_whitespace().map(str::parse::<f64>);
    Some(DaemonLoadV1 {
        one: fields.next()?.ok()?,
        five: fields.next()?.ok()?,
        fifteen: fields.next()?.ok()?,
    })
}

// #1623: macOS has no /proc/loadavg; read 1/5/15 minute load averages via libc::getloadavg.
#[cfg(target_os = "macos")]
fn load_average() -> Option<DaemonLoadV1> {
    let mut averages = [0.0_f64; 3];
    // SAFETY: averages provides 3 f64 slots, matching the count argument.
    let count = unsafe { nix::libc::getloadavg(averages.as_mut_ptr(), 3) };
    (count == 3).then_some(DaemonLoadV1 {
        one: averages[0],
        five: averages[1],
        fifteen: averages[2],
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn load_average() -> Option<DaemonLoadV1> {
    None
}

/// `GetDaemonInfo` -> `DaemonInfoV1` (client.rs:1377). Real: the build
/// commit, the start time and uptime, the schema version of the seed's
/// database, free space under the home, the load average. `supervisor_mode`
/// is `none` because no supervisor runs this daemon. Absent (the type's own
/// "not known"): everything that belonged to deploys, releases, the sandbox
/// base, the sleep hold, late wakes and the watchdog.
pub async fn daemon_info(daemon: &Arc<Daemon>) -> Result<Value> {
    let schema_version = daemon.read(|store| store.schema_user_version()).await?;
    let info = DaemonInfoV1 {
        connection_slots: None,
        build_sha: BUILD_SHA.to_string(),
        local_build: None,
        binary_sha256: None,
        started_at: daemon.started_at_rfc3339(),
        uptime_secs: daemon.started.elapsed().as_secs(),
        schema_version,
        disk_free: DaemonDiskFreeV1 {
            data_dir_free_bytes: free_bytes(&daemon.home),
            sandbox_base_free_bytes: None,
        },
        disk_reserve: None,
        load: load_average(),
        supervisor_mode: Some("none".to_string()),
        supervisor_binary: None,
        installed_tools: Vec::new(),
        last_deploy: None,
        build_cache_reclaim: None,
        sleep_hold: None,
        stale_tui: None,
        late_wakes: None,
        latest_watchdog_trip: None,
    };
    let mut value = serde_json::to_value(info)?;
    value["worker_fs_isolation"] = fence_status();
    Ok(value)
}

/// `GetHealthStatus` -> `HealthStatusResponse` (client.rs:3675).
///
/// Real: the pid and start time, the last command's duration, the persistence
/// queue, the size of
/// the last conversation poll, which provider CLIs are on the daemon's PATH,
/// the stored plan-window snapshots, and `supervisor_mode` (`none`).
/// The three CLI flags say "the CLI was found", not "a launch will be let
/// through": the fence decides that, and its state is the extra
/// `worker_fs_isolation` key. Every other provider flag is `false` because
/// this daemon launches no such route. The persistence queue is the real one
/// (depth and capacity of the writer the turns use). The project cache
/// numbers are `0`: this daemon has no project cache.
pub async fn health(daemon: &Arc<Daemon>) -> Result<Value> {
    let rate_limits = daemon
        .read(|store| store.load_provider_rate_limit_snapshots())
        .await?;
    let found = |name: &str| rsid_leaf::provider_cli::resolve(name).is_some();
    let status = HealthStatusResponse {
        daemon_pid: Some(std::process::id()),
        daemon_started_at: Some(daemon.started_at_rfc3339()),
        persistence_queue_depth: daemon.persistence.pending.load(Ordering::Relaxed),
        persistence_queue_capacity: daemon.persistence.capacity,
        last_command_duration_ms: daemon.last_command_ms.load(Ordering::Relaxed),
        project_cache_size: 0,
        project_cache_hits: 0,
        project_cache_misses: 0,
        last_poll_payload_bytes: daemon.last_poll_payload_bytes.load(Ordering::Relaxed),
        last_poll_event_count: daemon.last_poll_event_count.load(Ordering::Relaxed),
        provider_claude_available: found("claude"),
        provider_codex_available: found("codex"),
        provider_pioneer_available: false,
        provider_openrouter_available: false,
        provider_bedrock_available: false,
        provider_local_available: false,
        provider_antigravity_available: found("agy"),
        provider_codex_app_server_available: false,
        provider_harness_available: rsid_providers::harness_loop::available(&daemon.runtime),
        provider_clis_missing: rsid_leaf::provider_cli::missing_provider_clis(),
        rate_limits,
        latest_daemon_restart: None,
        worker_slice_memory_pressure: None,
        process_memory: None,
        provider_credentials: None,
        supervisor_mode: Some("none".to_string()),
        codegraph_unhealthy: Vec::new(),
        health_degraded: None,
    };
    let mut value = serde_json::to_value(status)?;
    value["worker_fs_isolation"] = fence_status();
    // #9521 outcome 5: switching the fence off is the operator's act over
    // this socket, and this is where it shows: how many of the sessions that
    // run now were started inside the fence, how many without it, and how
    // many this daemon did not start and cannot speak for.
    let sessions = daemon.read(|store| store.load_sessions()).await?;
    value["daemon_git"] = crate::sandbox::daemon_git_status();
    value["worker_fs_isolation_sessions"] =
        serde_json::to_value(daemon.sandboxes.live_fence_count(&sessions))?;
    Ok(value)
}

/// `GetDaemonConfig` -> `serde_json::Value` (client.rs:4642). The live
/// runtime configuration as the kept `RuntimeConfig::to_json` renders it, the
/// provenance of each stored setting, the billing modes, and the one-line
/// fence summary the Settings row shows. The keys the old daemon added for
/// subsystems that have left (cloud spend, OpenRouter spend, host load,
/// coordinator budgets, model-role warnings) are absent.
pub async fn get_config(daemon: &Arc<Daemon>) -> Result<Value> {
    // Value and provenance under the writers' lock, so they name one write.
    let _guard = daemon.config_update.lock().await;
    let mut config = daemon.runtime.to_json();
    let (provenance, billing) = daemon
        .read(|store| Ok((store.setting_provenance()?, store.billing_modes()?)))
        .await?;
    config["setting_provenance"] = serde_json::to_value(provenance)?;
    config["billing_modes"] = serde_json::to_value(billing)?;
    config["worker_fs_isolation_status"] = rsid_providers::worker_isolation::status()
        .summary_line()
        .into();
    Ok(config)
}

#[derive(serde::Deserialize)]
struct ConfigUpdate {
    field: String,
    value: Value,
}

#[derive(serde::Deserialize)]
struct ConfigUpdateBatch {
    updates: Vec<ConfigUpdate>,
}

/// The old daemon's bound on one batch.
const UPDATE_BATCH_MAX: usize = 64;

/// Field families this daemon refuses, each with the reason the caller is
/// told. In the old daemon each of these did more than store a row, and the
/// seed does not do that other thing; storing the row alone would show a
/// setting as in force when nothing applies it.
const REFUSED_FAMILIES: &[(&[&str], &str)] = &[
    (
        &[
            "openrouter_spend_cap_usd",
            "openrouter_spend_baseline_usd",
            "openrouter_spend_armed_at",
            "openrouter_spend_warn_pct",
        ],
        "the OpenRouter spend cap is armed by a probe of the account, which this daemon does not run",
    ),
    (
        &["cloud_spend_stop_line_usd", "cloud_spend_daily_cap_usd"],
        "the cloud spend caps are published to a caps file under the ledger lock, which this daemon does not do",
    ),
    (
        &[
            "rsid_scope_memory_high_mib",
            "rsid_scope_memory_max_mib",
            "rsid_scope_memory_swap_max_mib",
            "rsid_scope_cpu_weight",
            "worker_scope_memory_high_mib",
            "worker_scope_memory_max_mib",
            "worker_scope_memory_swap_max_mib",
            "worker_scope_cpu_weight",
        ],
        "the scope limits are applied to the systemd slice and its launcher snapshot as a set, which this daemon does not do: its worker slice runs at the built-in defaults",
    ),
    (
        &[
            "sandbox_build_cache_reclaim_enabled",
            "sandbox_build_cache_reclaim_ttl_secs",
            "sandbox_build_cache_reclaim_interval_secs",
            "sandbox_build_cache_reclaim_high_watermark_pct",
            "sandbox_build_cache_reclaim_low_watermark_pct",
            "sandbox_build_cache_reclaim_max_candidates",
        ],
        "no build-cache reclaim runs in this daemon (nothing that deletes is wired)",
    ),
    (
        &["turn_detach_enabled"],
        "detached turns run behind the turn shim, which this daemon neither starts nor stops",
    ),
];

fn refused_family(field: &str) -> Option<&'static str> {
    REFUSED_FAMILIES
        .iter()
        .find(|(fields, _)| fields.contains(&field))
        .map(|(_, reason)| *reason)
}

fn field_error(field: &str, error: impl std::fmt::Display) -> DaemonError {
    DaemonError::InvalidParam(format!("Invalid value for field '{field}': {error}"))
}

/// #9517: a setting whose value is a path inside the old harness's property
/// is never stored, whichever field carries it. A later step that reads the
/// stored value must not find the old installation there.
///
/// #9521 (the review of #9520): every string is judged, whatever else it
/// looks like. A value that holds `://` is no longer waved through as a URL:
/// `/srv/<old>/a://b` is a path, and a `file://` URL names one. A string that
/// is itself JSON (the form `worker_fs_isolation_extra_paths` takes beside a
/// real array) is decoded and judged again, and a part is stripped of the
/// quotes and brackets it may still carry. The cost is a refusal of a URL
/// whose host and path happen to spell an old-harness root; the message
/// names the path that was read out of it.
fn refuse_old_harness_paths(field: &str, value: &Value) -> Result<()> {
    let mut pending = vec![value.clone()];
    while let Some(value) = pending.pop() {
        match value {
            Value::String(text) => {
                for path in path_readings(&text) {
                    if let Err(refusal) = rsi_common::identity::check_not_old_harness(&path) {
                        return Err(field_error(field, refusal));
                    }
                }
                // What the string encodes, if it is JSON. A decoded string is
                // shorter than its encoding, so this ends.
                if let Ok(decoded @ (Value::Array(_) | Value::Object(_) | Value::String(_))) =
                    serde_json::from_str::<Value>(text.trim())
                {
                    pending.push(decoded);
                }
            }
            Value::Array(items) => pending.extend(items),
            Value::Object(map) => {
                for (key, value) in map {
                    pending.push(Value::String(key));
                    pending.push(value);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Every path a setting's text can be read as: the whole text, and each part
/// of it as a list (`,`, `:`, `;`, `=`, a blank or a line break between
/// entries), without surrounding quotes and brackets; the same again with
/// percent-escapes decoded. Absolute as written (and, behind a URL's `//`,
/// without the host), under each home of this user for `~`, `$HOME` and
/// `${HOME}`, and from the working directory when it is relative and has a
/// directory separator in it or starts with a dot.
///
/// Review 6d777bc2 (`config_path_filter_remaining_spellings`) named the
/// spellings added here. Still not read: `~<user>/…`, and a home known only
/// to NSS.
fn path_readings(text: &str) -> Vec<std::path::PathBuf> {
    const WRAPPING: [char; 8] = ['"', '\'', '[', ']', '{', '}', '<', '>'];
    let decoded = percent_decoded(text);
    let mut readings = Vec::new();
    for text in std::iter::once(text).chain(decoded.as_deref()) {
        let parts = text.split([',', ':', ';', '=', ' ', '\t', '\n']);
        for candidate in std::iter::once(text).chain(parts) {
            let candidate =
                candidate.trim_matches(|c: char| WRAPPING.contains(&c) || c.is_whitespace());
            if candidate.is_empty() {
                continue;
            }
            let in_home = ["~", "$HOME", "${HOME}"].iter().find_map(|home| {
                candidate
                    .strip_prefix(home)
                    .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            });
            if let Some(rest) = in_home {
                let rest = rest.trim_start_matches('/');
                readings.extend(
                    rsi_common::identity::old_harness::user_homes()
                        .into_iter()
                        .map(|home| home.join(rest)),
                );
            } else if let Some(behind) = candidate.strip_prefix("//") {
                // A URL's authority: the path as written, and without the host.
                readings.push(std::path::PathBuf::from(candidate));
                if let Some(slash) = behind.find('/') {
                    readings.push(std::path::PathBuf::from(&behind[slash..]));
                }
            } else if candidate.starts_with('/') {
                readings.push(std::path::PathBuf::from(candidate));
            } else if (candidate.contains('/') || candidate.starts_with('.'))
                && let Ok(cwd) = std::env::current_dir()
            {
                readings.push(cwd.join(candidate));
            }
        }
    }
    readings
}

/// `text` with `%XX` escapes decoded, when it has any and the result is text.
fn percent_decoded(text: &str) -> Option<String> {
    if !text.contains('%') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%' && at + 2 < bytes.len())
            .then(|| std::str::from_utf8(&bytes[at + 1..at + 3]).ok())
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// `UpdateDaemonConfig` -> the client reads no body (client.rs:4647, and the
/// batch form at 4663). One field (`{field, value}`) or several
/// (`{updates: [...]}`), all or nothing: every value is validated on a
/// scratch configuration first, the rows are written in one transaction, and
/// only then do the live values move.
///
/// - Refused, by name: [`REFUSED_FAMILIES`]; an unknown field; a value that
///   is a path in the old harness's property.
/// - Accepted: every other field `RuntimeConfig::stage_field` knows. It is
///   validated, stored in the seed's database (when the kept list of durable
///   fields names it) and published to the live configuration, so
///   `GetDaemonConfig` shows it and a restart keeps it. The launch path reads
///   the fields it has always read (the fence mode, provider launch options,
///   effort and model limits); a field that belongs to a subsystem this
///   daemon does not run is stored and read by nothing.
pub async fn update_config(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let (updates, batch) = if params.get("updates").is_some() {
        let batch: ConfigUpdateBatch = serde_json::from_value(params.clone()).map_err(invalid)?;
        (batch.updates, true)
    } else {
        let one: ConfigUpdate = serde_json::from_value(params.clone()).map_err(invalid)?;
        (vec![one], false)
    };
    if updates.is_empty() {
        return Err(invalid("updates must name at least one field"));
    }
    if updates.len() > UPDATE_BATCH_MAX {
        return Err(invalid(format!(
            "at most {UPDATE_BATCH_MAX} fields per update"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for update in &updates {
        if !seen.insert(update.field.as_str()) {
            return Err(invalid(format!(
                "field '{}' is named more than once",
                update.field
            )));
        }
        if let Some(reason) = refused_family(&update.field) {
            return Err(DaemonError::StructuredRpc {
                rpc_code: rsi_common::rpc::INVALID_PARAMS,
                message: format!(
                    "config_field_not_supported: field '{}' is refused: {reason}",
                    update.field
                ),
                data: json!({
                    "code": "config_field_not_supported",
                    "field": update.field,
                    "reason": reason,
                }),
            });
        }
        refuse_old_harness_paths(&update.field, &update.value)?;
    }

    // The locks of one update, always in this order: the spawn gate, the
    // authority fence, the configuration lock, the store. A launch takes the
    // spawn gate and, under it, the read side of the authority fence
    // (`launch_dispatch::check`), so the gate comes first here too. Review
    // b1ee156d found the two taken the other way round
    // (`hold_spawns_authority_fence_lock_inversion`): an update of the effort
    // ceiling and the fence mode together could stall against a launch until
    // the fence's 60 s wait ran out.
    //
    // Review 6d777bc2 (`config_update_spawn_gate_toctou`): a change of the
    // fence mode or of its extra paths holds the spawn gate from before it is
    // stored until it is published, so no provider that was planned under
    // the old mode starts after the new one was answered as stored.
    let _spawns = if updates.iter().any(|update| {
        update.field == "build_min_free_gib"
            || update.field == rsi_common::worker_fs_isolation::FIELD
            || update.field == rsi_common::worker_fs_isolation::EXTRA_PATHS_FIELD
    }) {
        Some(daemon.sandboxes.hold_spawns().await)
    } else {
        None
    };
    // #4829 by name: a write of the operator's launch-effort ceiling holds the
    // exclusive side of the authority fence around its commit, taken before
    // the store lock.
    let ceiling = rsid_store::store::KEY_ORCHESTRATION_MAX_CHILD_EFFORT;
    let _tightening = if updates.iter().any(|update| update.field == ceiling) {
        Some(rsid_providers::launch_dispatch::hold_tightening().await)
    } else {
        None
    };
    let _guard = daemon.config_update.lock().await;

    // Validate everything on a scratch configuration before anything moves.
    let scratch = RuntimeConfig::from_config(&rsid_store::config::Config::default());
    for update in &updates {
        match scratch.stage_field(&update.field, &update.value) {
            Ok(true) => {}
            Ok(false) => {
                return Err(DaemonError::InvalidParam(format!(
                    "Unknown config field: {}",
                    update.field
                )));
            }
            Err(error) => return Err(field_error(&update.field, error)),
        }
    }
    if seen.contains("build_volume_dir") && !scratch.build_volume_dir.read().is_empty() {
        let projects = daemon.read(|store| store.load_projects()).await?;
        crate::build_output::BuildDirectory::check(
            std::path::Path::new(&*scratch.build_volume_dir.read()),
            daemon.sandboxes.base(),
            &projects,
        )
        .map_err(|err| field_error("build_volume_dir", err))?;
    }
    if updates
        .iter()
        .any(|u| u.field == rsi_common::worker_fs_isolation::FIELD)
    {
        crate::harness_keys::check_mode(&daemon.home, scratch.worker_fs_isolation())?;
    }
    let rows: Vec<(String, Value)> = updates
        .iter()
        .filter_map(|update| {
            scratch
                .persisted_field_value(&update.field)
                .map(|value| (update.field.clone(), value))
        })
        .collect();
    let named: Vec<String> = updates.iter().map(|update| update.field.clone()).collect();
    if !rows.is_empty() {
        let rows = rows.clone();
        let named = named.clone();
        daemon
            .read(move |store| {
                let named: Vec<&str> = named.iter().map(String::as_str).collect();
                let stamp = SettingProvenanceV1::operator();
                rsid_store::store::daemon_settings::persist_runtime_config_batch_with_provenance(
                    store,
                    &rows,
                    &rsid_store::store::daemon_settings::BatchProvenance::Stamp(&stamp, &named),
                )
            })
            .await
            .map_err(|error| {
                DaemonError::Store(format!(
                    "Failed to persist daemon config fields: {error}; nothing was changed"
                ))
            })?;
    }
    let staged: Vec<(&str, &Value)> = updates
        .iter()
        .map(|update| (update.field.as_str(), &update.value))
        .collect();
    daemon.runtime.publish_staged(&scratch, &staged);

    let stored: Vec<&str> = rows.iter().map(|(field, _)| field.as_str()).collect();
    if batch {
        let mut fields: Vec<&str> = named.iter().map(String::as_str).collect();
        fields.sort_unstable();
        Ok(json!({ "ok": true, "fields": fields, "count": updates.len(), "stored": stored }))
    } else {
        Ok(json!({ "ok": true, "field": named[0], "stored": stored }))
    }
}

/// `GetUsageStats` -> `rsi_common::types::UsageStats` (client.rs:2597). Real:
/// the store's own aggregate over the seed's sessions.
pub async fn usage_stats(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: GetUsageStatsParams = params_or_default(params)?;
    let project_id = params.project_id.map(|id| id.to_string());
    let stats = daemon
        .read(move |store| store.usage_stats(project_id.as_deref()))
        .await?;
    Ok(serde_json::to_value(stats)?)
}

/// `GetModelControlStatus` -> `ModelControlStatusReport` (client.rs:2636).
/// Real: the store's model-control mode, policies and the invocations the
/// seed's own launches recorded.
pub async fn model_control_status(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: GetModelControlStatusParams = params_or_default(params)?;
    let report = daemon
        .read(move |store| store.build_model_control_status(params.recent_limit))
        .await?;
    Ok(serde_json::to_value(report)?)
}

/// `GetEfficiencyMetrics` -> `EfficiencyMetricsResponse` (client.rs:2617).
/// Real: the store's aggregate for the asked window. Landings come from a
/// git walk of a project repository in the old daemon; the seed walks none,
/// so the publication columns are what the store alone knows.
pub async fn efficiency_metrics(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: GetEfficiencyMetricsParams =
        serde_json::from_value(params.clone()).map_err(invalid)?;
    let response = daemon
        .read(move |store| store.efficiency_metrics(params, None))
        .await?;
    Ok(serde_json::to_value(response)?)
}

fn filesystem_stats(path: &std::path::Path) -> SandboxFilesystemStats {
    let empty = SandboxFilesystemStats {
        total_bytes: 0,
        available_bytes: 0,
        used_bytes: 0,
        used_percent: 0,
    };
    let Ok(stats) = nix::sys::statvfs::statvfs(path) else {
        return empty;
    };
    let unit = u64::from(stats.fragment_size());
    let total = u64::from(stats.blocks()).saturating_mul(unit);
    let available = u64::from(stats.blocks_available()).saturating_mul(unit);
    let used = total.saturating_sub(u64::from(stats.blocks_free()).saturating_mul(unit));
    let used_percent = if total == 0 {
        0
    } else {
        u8::try_from(used.saturating_mul(100) / total).unwrap_or(100)
    };
    SandboxFilesystemStats {
        total_bytes: total,
        available_bytes: available,
        used_bytes: used,
        used_percent,
    }
}

/// `GetSandboxStorageStatus` -> `SandboxBuildCacheReclaimReportWire`
/// (client.rs:4683, decoded and validated by `decode_sandbox_storage_report`).
///
/// A version 1 dry-run report with no candidates. Real: the filesystem
/// numbers, measured on the seed home. Chosen, and said here because an empty
/// value would otherwise read as false: `enabled` is `false` whatever the
/// stored setting says, because no reclaim pass runs in this daemon; the
/// thresholds beside it are the configured ones, which the report must carry
/// to validate.
pub fn sandbox_storage_status(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    #[derive(serde::Deserialize, Default)]
    struct Params {
        #[serde(default)]
        #[allow(dead_code)]
        include_proof_detail: bool,
    }
    let _params: Params = params_or_default(params)?;
    let filesystem = filesystem_stats(&daemon.home);
    let configured = daemon.runtime.sandbox_build_cache_reclaim_snapshot();
    let report = SandboxBuildCacheReclaimReport {
        version: SANDBOX_BUILD_CACHE_REPORT_VERSION,
        dry_run: true,
        enabled: false,
        config: SandboxBuildCacheReclaimConfig {
            enabled: false,
            ..configured
        },
        pressure_active_before: false,
        pressure_active_after: false,
        filesystem_before: filesystem,
        filesystem_after: filesystem,
        candidates_considered: 0,
        eligible_candidates: 0,
        skip_counts: std::collections::BTreeMap::new(),
        would_reclaim_count: 0,
        would_reclaim_bytes: 0,
        staged_count: 0,
        staged_bytes: 0,
        newly_staged_count: 0,
        newly_staged_bytes: 0,
        recovered_count: 0,
        recovered_bytes: 0,
        pending_count: 0,
        pending_bytes: 0,
        fully_removed_count: 0,
        reclaimed_bytes: 0,
        stopped_at_low_watermark: false,
        candidate_budget_exhausted: false,
        stop_reason: SandboxBuildCacheReclaimStopReason::NoCandidates,
    };
    Ok(serde_json::to_value(report)?)
}

/// `GetTargetPoolStatus` -> `TargetPoolStatus` (client.rs:4699). Empty: the
/// seed has no warm target pool and runs no pool script.
pub fn target_pool_status() -> Result<Value> {
    Ok(serde_json::to_value(TargetPoolStatus::default())?)
}
