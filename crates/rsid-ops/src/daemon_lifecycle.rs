//! Daemon start/stop journal (#3480).
//!
//! A daemon that stops again and again (a merge-gate batch whose test signals
//! the hub, a crash loop, an operator restarting it by hand) used to leave only
//! `daemon.log` pairs for every seat to trace by hand. This module keeps a
//! small append-only journal beside the daemon socket: one `start` record per
//! boot and one `stop` record when a shutdown begins, carrying the reason and
//! the lander and job units that were active. A start with no stop before the
//! next start is a stop nobody announced (a crash or a SIGKILL).
//! `health_anomaly` reads it to raise `daemon_restart_loop`.
//!
//! The journal is telemetry: every write is best effort and never fails a
//! start or a shutdown. It holds no secret and no operator data (pids, times,
//! a friction-code reason, unit names). The path is set once by `main`; with no
//! path (every unit test) nothing is written and nothing is read.

use crate::store::Store;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rsi_common::rolling_queue::RollingQueueEntryState;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// File name of the journal, beside the daemon socket.
pub const JOURNAL_FILE_NAME: &str = "daemon-lifecycle.jsonl";
/// The reason of an operator-requested deploy drain: the one announced stop.
pub const ANNOUNCED_REASON: &str = "drain_restart";
/// The reason shown for a stop that left no `stop` record.
pub const UNRECORDED_REASON: &str = "unrecorded";
/// The reason of a stop the watchdog caused (#4731): the supervisor restarts the
/// daemon after `process::exit`, so no shutdown path ran to write a `stop`;
/// startup backfills it from the imported restart evidence.
pub const WATCHDOG_REASON: &str = "watchdog";
/// #9224: longest restart id `health_anomaly` quotes from a watchdog stop's detail.
const MAX_RESTART_ID_BYTES: usize = 64;
/// #9224: longest failed-probe list quoted from a watchdog stop's detail.
const MAX_FAILED_PROBES_BYTES: usize = 120;
/// #8103: the host rebooted (the kernel boot id changed) after a recorded daemon shutdown.
pub const HOST_REBOOT_REASON: &str = "host_reboot";
/// #8103: the host rebooted (the kernel boot id changed) with no `stop` record: a host crash or hang.
pub const HOST_REBOOT_UNCLEAN_REASON: &str = "host_reboot_unclean";
/// Records kept; older ones are dropped at each start.
const MAX_RECORDS: usize = 64;
/// Active units one `stop` record names.
const MAX_ACTIVE_UNITS: usize = 6;
/// How long a shutdown waits for the store to name the active units.
const ACTIVE_UNITS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

static JOURNAL: OnceLock<PathBuf> = OnceLock::new();

/// One journal line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum JournalRecord {
    Start {
        pid: u32,
        at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot_id: Option<String>,
    },
    /// A shutdown began.
    Stop {
        pid: u32,
        at: String,
        reason: String,
        #[serde(default)]
        active: Vec<String>,
        /// Evidence for the reason, when a record has it (a watchdog `restart_id`
        /// and failed probes).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

/// One daemon stop, rebuilt from the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonStop {
    /// When the stopped process started, when the journal knows.
    pub started_at: Option<DateTime<Utc>>,
    /// When the stop began; for a stop with no record, when the next daemon
    /// started (an upper bound).
    pub stopped_at: DateTime<Utc>,
    /// The recorded reason, or [`UNRECORDED_REASON`].
    pub reason: String,
    /// Lander and job units active at the stop (empty when unknown).
    pub active: Vec<String>,
    /// Evidence for the reason, when the journal has it.
    pub detail: Option<String>,
}

impl DaemonStop {
    /// Only an operator deploy drain announces itself.
    #[must_use]
    pub fn is_announced_stop(&self) -> bool {
        self.reason == ANNOUNCED_REASON
    }

    /// A stop with a durable explanation that is not a crash: an operator deploy
    /// drain or a recorded watchdog restart (#4730). The merge queue does not
    /// hold an entry suspect for one.
    #[must_use]
    pub fn is_explained_stop(&self) -> bool {
        self.is_announced_stop() || self.reason == WATCHDOG_REASON
    }

    /// #8103: the stop is a host reboot, clean or not, not a daemon fault.
    #[must_use]
    pub fn is_host_reboot(&self) -> bool {
        self.reason == HOST_REBOOT_REASON || self.reason == HOST_REBOOT_UNCLEAN_REASON
    }

    /// Seconds the process ran (an upper bound for an unrecorded stop).
    #[must_use]
    pub fn uptime_secs(&self) -> Option<i64> {
        self.started_at
            .map(|started| (self.stopped_at - started).num_seconds().max(0))
    }
}

fn journal_stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn journal_parse_at(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// Set the journal path for this process (first call wins). Called once by
/// `main`; without it nothing is written or read.
pub fn set_journal_path(path: PathBuf) {
    let _ = JOURNAL.set(path);
}

/// The journal beside `socket_path`.
#[must_use]
pub fn journal_path_beside(socket_path: &Path) -> PathBuf {
    socket_path.with_file_name(JOURNAL_FILE_NAME)
}

/// Parse journal text; malformed lines are skipped.
#[must_use]
pub fn parse_journal_records(text: &str) -> Vec<JournalRecord> {
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn read_journal_records(path: &Path) -> Vec<JournalRecord> {
    std::fs::read_to_string(path)
        .map(|text| parse_journal_records(&text))
        .unwrap_or_default()
}

/// The stops `records` hold, oldest first. The newest `start` with no later
/// record is the live daemon, not a stop.
#[must_use]
pub fn stops_from_journal(records: &[JournalRecord]) -> Vec<DaemonStop> {
    let mut stops = Vec::new();
    // The process that has started and not (yet) been seen to stop.
    let mut running: Option<(u32, DateTime<Utc>, Option<&str>)> = None;
    let mut last_recorded: Option<(usize, &str)> = None;
    for record in records {
        match record {
            JournalRecord::Start { pid, at, boot_id } => {
                let Some(at) = journal_parse_at(at) else {
                    continue;
                };
                let boot_id = boot_id.as_deref();
                if let Some((_, started, previous_boot)) = running.take() {
                    let host_rebooted =
                        matches!((previous_boot, boot_id), (Some(a), Some(b)) if a != b);
                    let reason = if host_rebooted {
                        HOST_REBOOT_UNCLEAN_REASON
                    } else {
                        UNRECORDED_REASON
                    };
                    stops.push(DaemonStop {
                        started_at: Some(started),
                        stopped_at: at,
                        reason: reason.to_owned(),
                        active: Vec::new(),
                        detail: None,
                    });
                } else if let (Some((index, previous_boot)), Some(boot)) = (last_recorded, boot_id)
                    && previous_boot != boot
                    && let Some(stop) = stops.get_mut(index)
                    && !stop.is_explained_stop()
                {
                    let recorded = format!("recorded_reason={}", stop.reason);
                    stop.detail = Some(match stop.detail.take() {
                        Some(detail) => format!("{recorded} {detail}"),
                        None => recorded,
                    });
                    stop.reason = HOST_REBOOT_REASON.to_owned();
                }
                last_recorded = None;
                running = Some((*pid, at, boot_id));
            }
            JournalRecord::Stop {
                pid,
                at,
                reason,
                active,
                detail,
            } => {
                let Some(at) = journal_parse_at(at) else {
                    continue;
                };
                let started_at = match running {
                    Some((running_pid, started, boot_id)) if running_pid == *pid => {
                        running = None;
                        last_recorded = boot_id.map(|boot| (stops.len(), boot));
                        Some(started)
                    }
                    _ => None,
                };
                stops.push(DaemonStop {
                    started_at,
                    stopped_at: at,
                    reason: reason.clone(),
                    active: active.clone(),
                    detail: detail.clone(),
                });
            }
        }
    }
    stops
}

/// Append one record. Best effort.
fn journal_append(path: &Path, record: &JournalRecord) {
    let Ok(line) = serde_json::to_string(record) else {
        return;
    };
    let result = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{line}"));
    if let Err(error) = result {
        tracing::warn!(%error, path = %path.display(), "daemon lifecycle journal not written");
    }
}

/// JournalRecord this boot at `path`, trimming the journal to its newest records
/// (written aside and renamed, so a reader never sees half a file).
pub fn journal_record_start_at(path: &Path, pid: u32, now: DateTime<Utc>) {
    journal_record_start_with_boot_at(path, pid, None, now);
}

pub fn journal_record_start_with_boot_at(
    path: &Path,
    pid: u32,
    boot_id: Option<String>,
    now: DateTime<Utc>,
) {
    let mut records = read_journal_records(path);
    records.push(JournalRecord::Start {
        pid,
        at: journal_stamp(now),
        boot_id,
    });
    if records.len() > MAX_RECORDS {
        records.drain(..records.len() - MAX_RECORDS);
    }
    let text: String = records
        .iter()
        .filter_map(|record| serde_json::to_string(record).ok())
        .map(|line| line + "\n")
        .collect();
    let staged = path.with_extension("tmp");
    let result = std::fs::write(&staged, text).and_then(|()| std::fs::rename(&staged, path));
    if let Err(error) = result {
        tracing::warn!(%error, path = %path.display(), "daemon lifecycle journal not written");
    }
}

/// Record that this process began (no-op without [`set_journal_path`]).
pub fn journal_record_start() {
    let Some(path) = JOURNAL.get() else {
        return;
    };
    let now = Utc::now();
    record_late_start(&read_journal_records(path), host_boot(), now);
    journal_record_start_with_boot_at(path, std::process::id(), host_boot_id(), now);
}

/// Record that this process began to shut down for `reason` (no-op without
/// [`set_journal_path`]). The reason is the same friction code `mark_shutdown_begun` takes.
pub fn journal_record_stop_at(
    path: &Path,
    pid: u32,
    reason: &str,
    active: Vec<String>,
    now: DateTime<Utc>,
) {
    journal_record_stop_detail_at(path, pid, reason, active, None, now);
}

/// [`journal_record_stop_at`] with the evidence for the reason (#5876: who asked).
pub fn journal_record_stop_detail_at(
    path: &Path,
    pid: u32,
    reason: &str,
    active: Vec<String>,
    detail: Option<String>,
    now: DateTime<Utc>,
) {
    let mut active = active;
    active.truncate(MAX_ACTIVE_UNITS);
    journal_append(
        path,
        &JournalRecord::Stop {
            pid,
            at: journal_stamp(now),
            reason: reason.to_owned(),
            active,
            detail,
        },
    );
}

/// File name of the restart-request attribution log, beside the daemon socket.
pub const RESTART_REQUEST_FILE_NAME: &str = "restart-requests.jsonl";
/// How far before a stop a restart request still explains it. An installer
/// writes its request, then waits on `systemctl restart`, which stops the unit
/// within seconds; the window also covers the pre-restart drain hook.
const RESTART_REQUEST_WINDOW_SECS: i64 = 300;
/// Longest value kept from one request field.
const RESTART_REQUEST_FIELD_CAP: usize = 160;

/// The restart-request log beside `socket_path`.
#[must_use]
pub fn restart_request_path_beside(socket_path: &Path) -> PathBuf {
    socket_path.with_file_name(RESTART_REQUEST_FILE_NAME)
}

/// Printable ASCII only, capped, so a request line cannot forge journal text.
fn restart_request_field(value: &serde_json::Value) -> Option<String> {
    let text = match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Number(number) => number.to_string(),
        _ => return None,
    };
    let clean: String = text
        .chars()
        .filter(|ch| ch.is_ascii_graphic() || *ch == ' ')
        .take(RESTART_REQUEST_FIELD_CAP)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// The newest restart request in `text` made at most
/// [`RESTART_REQUEST_WINDOW_SECS`] before `now`, rendered as one
/// `restart_request key=value ...` line. A caller that stops the managed
/// `seedd.service` through systemd (`make release-install`, an operator's own
/// `systemctl --user restart`) is invisible to the daemon: the SIGTERM sender
/// is systemd, not the caller. Callers append one JSON line here first.
#[must_use]
pub fn recent_restart_request(text: &str, now: DateTime<Utc>) -> Option<String> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|request| {
            let at = journal_parse_at(request.get("at")?.as_str()?)?;
            let age = (now - at).num_seconds();
            (0..=RESTART_REQUEST_WINDOW_SECS)
                .contains(&age)
                .then_some((at, request))
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, request)| {
            let mut line = String::from("restart_request");
            for key in ["at", "caller", "pid", "ppid", "parent_comm", "unit", "cmd"] {
                if let Some(value) = request.get(key).and_then(restart_request_field) {
                    let value = if key == "cmd" {
                        format!("\"{value}\"")
                    } else {
                        value.replace(' ', "_")
                    };
                    line.push_str(&format!(" {key}={value}"));
                }
            }
            line
        })
}

/// The `detail` of a stop begun at `now`: the signal's sender (when it was a
/// signal) and any restart request that explains it. `None` when neither is
/// known.
#[must_use]
pub fn stop_detail(
    signal: Option<String>,
    requests_text: Option<&str>,
    now: DateTime<Utc>,
) -> Option<String> {
    let request = requests_text.and_then(|text| recent_restart_request(text, now));
    match (signal, request) {
        (Some(signal), Some(request)) => Some(format!("{signal}; {request}")),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

/// The lander entries gating and the job units running now, for a `stop`
/// record. Waits at most [`ACTIVE_UNITS_LOCK_WAIT`] for the store: a shutdown
/// never blocks on telemetry, and an unknown set is recorded as empty.
pub async fn journal_active_units(store: &Arc<rsid_core::store_lock::Mutex<Store>>) -> Vec<String> {
    let Ok(guard) = tokio::time::timeout(ACTIVE_UNITS_LOCK_WAIT, store.lock()).await else {
        return Vec::new();
    };
    let mut units = Vec::new();
    if let Ok(entries) = guard.list_rolling_queue_entries(Some(RollingQueueEntryState::Gating), 16)
    {
        units.extend(entries.into_iter().map(|(entry, _)| {
            let short: String = entry.source_commit.chars().take(12).collect();
            format!("lander:entry={}:source={short}", entry.id)
        }));
    }
    if let Ok(jobs) = guard.list_running_agent_jobs() {
        units.extend(
            jobs.into_iter()
                .map(|row| format!("job:{}:{}", row.job.kind.as_str(), row.job.unit_name)),
        );
    }
    units
}

/// JournalRecord the start of a shutdown for `reason` with the units active now
/// (no-op without [`set_journal_path`]). Call right after `mark_shutdown_begun`.
pub async fn journal_record_stop(store: &Arc<rsid_core::store_lock::Mutex<Store>>, reason: &str) {
    journal_record_stop_from(store, reason, None).await;
}

/// [`journal_record_stop`] naming the signal's sender (`signal` is the
/// `signal_sender::describe` line) and any restart request that explains the
/// stop (#5876).
pub async fn journal_record_stop_from(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    reason: &str,
    signal: Option<String>,
) {
    let Some(path) = JOURNAL.get() else { return };
    let active = journal_active_units(store).await;
    let now = Utc::now();
    let requests = std::fs::read_to_string(path.with_file_name(RESTART_REQUEST_FILE_NAME)).ok();
    let detail = stop_detail(signal, requests.as_deref(), now);
    journal_record_stop_detail_at(path, std::process::id(), reason, active, detail, now);
}

/// Every record the journal holds, oldest first (#5232: the scorecard counts
/// starts). Empty without [`set_journal_path`].
#[must_use]
pub fn journal_records() -> Vec<JournalRecord> {
    JOURNAL
        .get()
        .map(|path| read_journal_records(path))
        .unwrap_or_default()
}

/// Every stop the journal holds, oldest first. Empty without [`set_journal_path`].
#[must_use]
pub fn journal_stops() -> Vec<DaemonStop> {
    JOURNAL
        .get()
        .map(|path| stops_from_journal(&read_journal_records(path)))
        .unwrap_or_default()
}

/// One watchdog restart, as the lifecycle journal needs it (#4731).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogStop {
    /// When the watchdog observed the trip.
    pub observed_at: DateTime<Utc>,
    /// `restart_id=<id> failed_probes=<probes>`.
    pub detail: String,
}

impl WatchdogStop {
    /// The journal view of one imported watchdog restart record.
    #[must_use]
    pub fn new(id: impl std::fmt::Display, observed_at: DateTime<Utc>, probes: &[String]) -> Self {
        let probes = if probes.is_empty() {
            "none_recorded".to_owned()
        } else {
            probes.join(",")
        };
        Self {
            observed_at,
            detail: format!("restart_id={id} failed_probes={probes}"),
        }
    }
}

/// The journal view of every record the startup sidecar import committed
/// (#4731 through #4884's import path), history-only records included: a
/// stale trip still ended a process. A retained sidecar is not journaled yet;
/// the start that imports it backfills it then, and a re-import adds nothing.
#[must_use]
pub fn watchdog_stops_for_import(
    import: &rsid_store::daemon_restart_persistence::WatchdogSidecarImport,
) -> Vec<WatchdogStop> {
    import
        .imported
        .iter()
        .map(|record| WatchdogStop::new(record.id, record.observed_at, &record.failed_probes))
        .collect()
}

/// Slack when pairing a restart's `observed_at` with a process's lifetime.
const WATCHDOG_PAIRING_SLACK_SECS: i64 = 5;

/// `records` with a `watchdog` stop added for each restart in `restarts` whose
/// trip falls in the lifetime of a process that left no `stop` (#4731). A
/// watchdog exit goes through `process::exit`, so no shutdown path wrote one;
/// the restart evidence the next start imports is the only record. The stop is
/// placed before the `start` that ended the gap, so pairing stays in order.
/// Returns `None` when nothing changed (also on a re-import).
#[must_use]
pub fn with_watchdog_stops(
    records: &[JournalRecord],
    restarts: &[WatchdogStop],
) -> Option<Vec<JournalRecord>> {
    let slack = Duration::seconds(WATCHDOG_PAIRING_SLACK_SECS);
    // (index of the start that ended the gap, pid and start of the lost process)
    let mut gaps: Vec<(usize, u32, DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    let mut running: Option<(u32, DateTime<Utc>)> = None;
    for (index, record) in records.iter().enumerate() {
        match record {
            JournalRecord::Start { pid, at, .. } => {
                let Some(at) = journal_parse_at(at) else {
                    continue;
                };
                if let Some((lost_pid, started)) = running.take() {
                    gaps.push((index, lost_pid, started, at));
                }
                running = Some((*pid, at));
            }
            JournalRecord::Stop { pid, .. } => {
                if running.is_some_and(|(running_pid, _)| running_pid == *pid) {
                    running = None;
                }
            }
        }
    }
    let mut added: Vec<(usize, JournalRecord)> = Vec::new();
    for restart in restarts {
        let Some(&(index, pid, _, _)) = gaps.iter().rev().find(|(index, _, started, ended)| {
            restart.observed_at >= *started - slack
                && restart.observed_at <= *ended + slack
                && !added.iter().any(|(taken, _)| taken == index)
        }) else {
            continue;
        };
        added.push((
            index,
            JournalRecord::Stop {
                pid,
                at: journal_stamp(restart.observed_at),
                reason: WATCHDOG_REASON.to_owned(),
                active: Vec::new(),
                detail: Some(restart.detail.clone()),
            },
        ));
    }
    if added.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(records.len() + added.len());
    for (index, record) in records.iter().enumerate() {
        if let Some((_, stop)) = added.iter().find(|(at, _)| *at == index) {
            out.push(stop.clone());
        }
        out.push(record.clone());
    }
    Some(out)
}

/// Backfill the `watchdog` stops for `restarts` into the journal at `path`
/// (written aside and renamed). Best effort; returns how many were added.
pub fn journal_backfill_watchdog_stops_at(path: &Path, restarts: &[WatchdogStop]) -> usize {
    let records = read_journal_records(path);
    let Some(updated) = with_watchdog_stops(&records, restarts) else {
        return 0;
    };
    let text: String = updated
        .iter()
        .filter_map(|record| serde_json::to_string(record).ok())
        .map(|line| line + "\n")
        .collect();
    let staged = path.with_extension("tmp");
    match std::fs::write(&staged, text).and_then(|()| std::fs::rename(&staged, path)) {
        Ok(()) => updated.len() - records.len(),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "daemon lifecycle journal not written");
            0
        }
    }
}

/// Backfill the `watchdog` stops for `restarts` into this process's journal
/// (no-op without [`set_journal_path`]).
pub fn journal_backfill_watchdog_stops(restarts: &[WatchdogStop]) -> usize {
    JOURNAL
        .get()
        .map_or(0, |path| journal_backfill_watchdog_stops_at(path, restarts))
}

/// The newest stop in `stops` when it has a durable explanation (an operator
/// deploy drain or a recorded watchdog restart). The daemon
/// that is running now is not a stop, so the newest stop is the one that just
/// ended the previous process (#4730).
#[must_use]
pub fn newest_explained_stop(stops: &[DaemonStop]) -> Option<&DaemonStop> {
    stops.last().filter(|stop| stop.is_explained_stop())
}

/// #9224: a restart nobody ordered, as the journal recorded it: the stop the watchdog caused, the restart id and failed probes its detail carries, and when the daemon that replaced it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogRestart {
    /// #9224: the durable restart id of the trip: one episode for `ignore`.
    pub restart_id: String,
    /// #9224: the closed failed-probe codes, `none_recorded` when the record names none.
    pub failed_probes: String,
    /// #9224: when the watchdog ended the previous daemon.
    pub stopped_at: DateTime<Utc>,
    /// #9224: when the daemon that replaced it started, when the journal shows it.
    pub restarted_at: Option<DateTime<Utc>>,
    /// #9224: the build that replaced it, when the caller knows it.
    pub build: Option<String>,
}

/// #9224: one `key=value` field of a stop detail, bounded and printable so a corrupt journal line can never forge text into a health condition.
fn detail_field(detail: &str, key: &str, cap: usize) -> Option<String> {
    let value = detail
        .split_whitespace()
        .find_map(|field| field.strip_prefix(key)?.strip_prefix('='))?;
    (!value.is_empty() && value.len() <= cap && value.chars().all(|ch| ch.is_ascii_graphic()))
        .then(|| value.to_owned())
}

/// #9224: the newest stop in `records` when the watchdog caused it, with the start that replaced it; a drain, a clean or unrecorded stop, an unknown reason and a detail without a restart id are `None`, and a missing, truncated or malformed journal is quiet, never an error.
#[must_use]
pub fn watchdog_restart_from_journal(records: &[JournalRecord]) -> Option<WatchdogRestart> {
    let stops = stops_from_journal(records);
    let stop = stops.last().filter(|stop| stop.reason == WATCHDOG_REASON)?;
    let detail = stop.detail.as_deref()?;
    let restart_id = detail_field(detail, "restart_id", MAX_RESTART_ID_BYTES)?;
    let failed_probes = detail_field(detail, "failed_probes", MAX_FAILED_PROBES_BYTES)
        .unwrap_or_else(|| "none_recorded".to_owned());
    let restarted_at = records.iter().rev().find_map(|record| match record {
        JournalRecord::Start { at, .. } => journal_parse_at(at).filter(|at| *at >= stop.stopped_at),
        JournalRecord::Stop { .. } => None,
    });
    Some(WatchdogRestart {
        restart_id,
        failed_probes,
        stopped_at: stop.stopped_at,
        restarted_at,
        build: None,
    })
}

/// #9224: [`watchdog_restart_from_journal`] over this process's journal, naming `build` as the build that came back; empty without [`set_journal_path`].
#[must_use]
pub fn watchdog_restart_recorded(build: Option<&str>) -> Option<WatchdogRestart> {
    let path = JOURNAL.get()?;
    let mut restart = watchdog_restart_from_journal(&read_journal_records(path))?;
    restart.build = build.map(str::to_owned);
    Some(restart)
}

/// The unannounced stops in `stops` that fall inside the window.
#[must_use]
pub fn unannounced_within(
    stops: &[DaemonStop],
    now: DateTime<Utc>,
    window: Duration,
) -> Vec<DaemonStop> {
    stops
        .iter()
        .filter(|stop| !stop.is_announced_stop() && now - stop.stopped_at <= window)
        .cloned()
        .collect()
}

/// When the host booted, as far as this platform can say (hub #4895).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostBoot {
    /// The host booted at this instant.
    At(DateTime<Utc>),
    /// This platform has no boot-time source here: the late-start check is off.
    Unsupported,
    /// The platform source exists but could not be read or parsed.
    Unreadable,
}

/// The first daemon start of a host boot came too long after the boot
/// ([`rsi_common::health_anomaly::KIND_DAEMON_LATE_START`], hub #4895).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LateStart {
    /// When this daemon process started: the condition's subject.
    pub started_at: DateTime<Utc>,
    /// When the host booted.
    pub booted_at: DateTime<Utc>,
    /// Seconds between the two.
    pub lag_secs: i64,
}

#[must_use]
pub fn parse_boot_id(text: &str) -> Option<String> {
    let id = text.trim().to_ascii_lowercase();
    (!id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        .then_some(id)
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn host_boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .as_deref()
        .and_then(parse_boot_id)
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn host_boot_id() -> Option<String> {
    None
}

/// The boot instant in `/proc/stat` text (`btime <epoch seconds>`).
#[must_use]
pub fn parse_proc_stat_btime(text: &str) -> Option<DateTime<Utc>> {
    let secs: i64 = text
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    DateTime::from_timestamp(secs, 0)
}

/// The host boot instant. `btime` is wall clock minus time since boot with
/// suspend included, so a laptop that slept does not look freshly booted.
#[cfg(target_os = "linux")]
#[must_use]
pub fn host_boot() -> HostBoot {
    match std::fs::read_to_string("/proc/stat")
        .ok()
        .as_deref()
        .and_then(parse_proc_stat_btime)
    {
        Some(at) => HostBoot::At(at),
        None => HostBoot::Unreadable,
    }
}

/// Portable fallback: no boot source, so the late-start check is explicitly off.
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn host_boot() -> HostBoot {
    HostBoot::Unsupported
}

/// Whether the daemon starting at `started_at` is the first of its host boot
/// and came more than `threshold_secs` after it. `records` is the journal
/// before this start is appended: any earlier record at or after the boot
/// proves a daemon ran since, so an ordinary restart long after boot is quiet
/// and one boot is one episode. The journal keeps its newest records, so a
/// daemon that ran since the boot always leaves one.
#[must_use]
pub fn late_start(
    records: &[JournalRecord],
    boot: HostBoot,
    started_at: DateTime<Utc>,
    threshold_secs: i64,
) -> Option<LateStart> {
    let HostBoot::At(booted_at) = boot else {
        return None;
    };
    let lag_secs = (started_at - booted_at).num_seconds();
    if lag_secs <= threshold_secs {
        return None;
    }
    let ran_since_boot = records.iter().any(|record| {
        let at = match record {
            JournalRecord::Start { at, .. } | JournalRecord::Stop { at, .. } => at,
        };
        journal_parse_at(at).is_some_and(|at| at >= booted_at)
    });
    if ran_since_boot {
        return None;
    }
    Some(LateStart {
        started_at,
        booted_at,
        lag_secs,
    })
}

static LATE_START: OnceLock<LateStart> = OnceLock::new();

/// What this process recorded at its start, if it was a late first start.
#[must_use]
pub fn late_start_recorded() -> Option<LateStart> {
    LATE_START.get().copied()
}

fn record_late_start(records: &[JournalRecord], boot: HostBoot, started_at: DateTime<Utc>) {
    if boot == HostBoot::Unreadable {
        tracing::warn!("host boot time unreadable: the late daemon start check is off");
    }
    let Some(late) = late_start(
        records,
        boot,
        started_at,
        rsi_common::health_anomaly::DAEMON_LATE_START_SECS,
    ) else {
        return;
    };
    tracing::warn!(
        lag_secs = late.lag_secs,
        "daemon started late after host boot"
    );
    let _ = LATE_START.set(late);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-21T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::minutes(minutes)
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rsid-lifecycle-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(JOURNAL_FILE_NAME)
    }

    #[test]
    fn a_stop_is_paired_with_its_start_and_names_the_active_units() {
        let path = scratch("paired");
        journal_record_start_at(&path, 10, at(0));
        journal_record_stop_at(&path, 10, "ctrl_c", vec!["lander:entry=a".into()], at(4));
        journal_record_start_at(&path, 11, at(5));
        let stops = stops_from_journal(&read_journal_records(&path));
        assert_eq!(stops.len(), 1, "the live daemon is not a stop");
        assert_eq!(stops[0].reason, "ctrl_c");
        assert_eq!(stops[0].uptime_secs(), Some(240));
        assert_eq!(stops[0].active, vec!["lander:entry=a".to_owned()]);
        assert!(!stops[0].is_announced_stop());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn request_line(minutes: i64, caller: &str) -> String {
        format!(
            r#"{{"at":"{}","caller":"{caller}","pid":4242,"ppid":4000,"parent_comm":"make","unit":"rsid.service","cmd":"scripts/install-release.sh"}}"#,
            journal_stamp(at(minutes))
        )
    }

    #[test]
    fn a_managed_unit_restart_request_names_its_caller_in_the_stop_5876() {
        let text = format!(
            "{}\nnot json\n{}\n",
            request_line(-60, "old_install"),
            request_line(1, "install_release")
        );
        let line = recent_restart_request(&text, at(2)).expect("a request within the window");
        assert!(line.starts_with("restart_request "), "{line}");
        assert!(line.contains("caller=install_release"), "{line}");
        assert!(
            line.contains("pid=4242 ppid=4000 parent_comm=make"),
            "{line}"
        );
        assert!(line.contains("unit=rsid.service"), "{line}");
        assert!(
            line.contains("cmd=\"scripts/install-release.sh\""),
            "{line}"
        );
        assert!(!line.contains("old_install"), "{line}");
    }

    #[test]
    fn a_stale_or_future_restart_request_explains_nothing_5876() {
        let stale = request_line(-6, "install_release");
        assert_eq!(recent_restart_request(&stale, at(0)), None);
        let future = request_line(5, "install_release");
        assert_eq!(recent_restart_request(&future, at(0)), None);
        assert_eq!(recent_restart_request("", at(0)), None);
    }

    #[test]
    fn a_request_line_cannot_forge_journal_text_5876() {
        let text = format!(
            r#"{{"at":"{}","caller":"x\ny=z","pid":1}}"#,
            journal_stamp(at(0))
        );
        let line = recent_restart_request(&text, at(0)).unwrap();
        assert!(!line.contains('\n'), "{line:?}");
        assert!(line.contains("caller=xy=z"), "{line}");
    }

    #[test]
    fn the_stop_detail_joins_the_signal_sender_and_the_restart_request_5876() {
        let requests = request_line(0, "install_release");
        let signal = Some("SIGTERM sender_pid=1 sender_comm=systemd".to_owned());
        let both = stop_detail(signal.clone(), Some(&requests), at(1)).unwrap();
        assert!(both.starts_with("SIGTERM sender_pid=1"), "{both}");
        assert!(both.contains("; restart_request "), "{both}");
        assert!(both.contains("caller=install_release"), "{both}");
        let only_signal = stop_detail(signal, None, at(1)).unwrap();
        assert!(!only_signal.contains("restart_request"), "{only_signal}");
        let only_request = stop_detail(None, Some(&requests), at(1)).unwrap();
        assert!(
            only_request.starts_with("restart_request "),
            "{only_request}"
        );
        assert_eq!(stop_detail(None, None, at(1)), None);
    }

    #[test]
    fn a_stop_detail_survives_the_journal_round_trip_5876() {
        let path = scratch("detail");
        journal_record_start_at(&path, 10, at(0));
        journal_record_stop_detail_at(
            &path,
            10,
            "sigterm",
            Vec::new(),
            Some("SIGTERM sender_pid=1; restart_request caller=install_release".to_owned()),
            at(4),
        );
        journal_record_start_at(&path, 11, at(5));
        let stops = stops_from_journal(&read_journal_records(&path));
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].reason, "sigterm");
        assert_eq!(
            stops[0].detail.as_deref(),
            Some("SIGTERM sender_pid=1; restart_request caller=install_release")
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_restart_request_log_sits_beside_the_socket_5876() {
        assert_eq!(
            restart_request_path_beside(Path::new("/home/u/.rsi/daemon.sock")),
            Path::new("/home/u/.rsi").join(RESTART_REQUEST_FILE_NAME)
        );
    }
    #[test]
    fn a_start_with_no_stop_before_the_next_start_is_an_unrecorded_stop() {
        let path = scratch("lost");
        journal_record_start_at(&path, 10, at(0));
        journal_record_start_at(&path, 11, at(30));
        let stops = stops_from_journal(&read_journal_records(&path));
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].reason, UNRECORDED_REASON);
        assert_eq!(stops[0].uptime_secs(), Some(30 * 60));
        assert!(!stops[0].is_announced_stop());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_operator_deploy_drain_is_announced_and_never_counted() {
        let path = scratch("drain");
        journal_record_start_at(&path, 10, at(0));
        journal_record_stop_at(&path, 10, ANNOUNCED_REASON, Vec::new(), at(10));
        journal_record_start_at(&path, 11, at(11));
        journal_record_stop_at(&path, 11, "sigterm", Vec::new(), at(20));
        let stops = stops_from_journal(&read_journal_records(&path));
        let counted = unannounced_within(&stops, at(30), Duration::hours(2));
        assert_eq!(counted.len(), 1);
        assert_eq!(counted[0].reason, "sigterm");
        // A stop older than the window is forgotten.
        assert!(unannounced_within(&stops, at(20 + 121), Duration::hours(2)).is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_watchdog_restart_backfills_a_watchdog_stop_naming_its_evidence_4731() {
        let path = scratch("watchdog");
        journal_record_start_at(&path, 10, at(0));
        // The watchdog exits the process: no stop is written.
        journal_record_start_at(&path, 11, at(30));
        let trip = WatchdogStop::new(
            "5e9c1b4c",
            at(29),
            &["rpc_timeout".to_owned(), "store".to_owned()],
        );
        assert_eq!(
            journal_backfill_watchdog_stops_at(&path, std::slice::from_ref(&trip)),
            1
        );
        // A re-import adds nothing.
        assert_eq!(journal_backfill_watchdog_stops_at(&path, &[trip]), 0);
        let stops = stops_from_journal(&read_journal_records(&path));
        assert_eq!(stops.len(), 1, "one stop, not an unrecorded one as well");
        assert_eq!(stops[0].reason, WATCHDOG_REASON);
        assert_eq!(stops[0].uptime_secs(), Some(29 * 60));
        let detail = stops[0].detail.clone().unwrap_or_default();
        assert!(detail.contains("restart_id=5e9c1b4c"), "{detail}");
        assert!(
            detail.contains("failed_probes=rpc_timeout,store"),
            "{detail}"
        );
        assert!(!stops[0].is_announced_stop());
        assert!(stops[0].is_explained_stop());
        assert!(newest_explained_stop(&stops).is_some());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// #4884 kept #4731: a record the startup sidecar import commits through
    /// `Store::import_watchdog_restart_sidecars` backfills a `watchdog` stop,
    /// and the next start (sidecar gone) adds none.
    #[test]
    fn the_sidecar_import_path_backfills_the_watchdog_stop_4884() {
        use rsid_store::store_support::restart_record::{
            RestartRecord, sidecar_path, write_restart_record,
        };
        let directory = tempfile::tempdir().expect("data directory");
        let store = Store::open_test_fixture(&directory.path().join("seed.db")).expect("store");
        let started = Utc::now() - Duration::minutes(30);
        let observed_at = Utc::now() - Duration::seconds(10);
        let record = RestartRecord {
            version: 1,
            id: uuid::Uuid::new_v4(),
            observed_at,
            last_healthy_at: observed_at - Duration::seconds(30),
            failed_probes: vec!["rpc_timeout".into()],
        };
        write_restart_record(&sidecar_path(directory.path(), record.id), &record).unwrap();
        let path = directory.path().join(JOURNAL_FILE_NAME);
        journal_record_start_at(&path, 10, started);
        // The watchdog exits the process: no stop is written.
        journal_record_start_at(&path, 11, Utc::now());

        let import = store.import_watchdog_restart_sidecars(directory.path());
        assert_eq!(import.imported, vec![record.clone()]);
        assert_eq!(
            journal_backfill_watchdog_stops_at(&path, &watchdog_stops_for_import(&import)),
            1
        );
        let stops = stops_from_journal(&read_journal_records(&path));
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].reason, WATCHDOG_REASON);
        let detail = stops[0].detail.clone().unwrap_or_default();
        assert!(
            detail.contains(&format!("restart_id={}", record.id)),
            "{detail}"
        );
        assert!(detail.contains("failed_probes=rpc_timeout"), "{detail}");

        let again = store.import_watchdog_restart_sidecars(directory.path());
        assert!(again.imported.is_empty());
        assert_eq!(
            journal_backfill_watchdog_stops_at(&path, &watchdog_stops_for_import(&again)),
            0
        );
    }

    #[test]
    fn only_the_gap_holding_the_trip_is_backfilled_and_a_crash_stays_unexplained_4730() {
        let path = scratch("gaps");
        journal_record_start_at(&path, 10, at(0));
        journal_record_start_at(&path, 11, at(20)); // pid 10 lost, no evidence
        journal_record_start_at(&path, 12, at(40)); // pid 11 lost to the watchdog
        let trip = WatchdogStop::new("07f9147a", at(39), &["rpc".to_owned()]);
        assert_eq!(journal_backfill_watchdog_stops_at(&path, &[trip]), 1);
        let stops = stops_from_journal(&read_journal_records(&path));
        let reasons: Vec<&str> = stops.iter().map(|stop| stop.reason.as_str()).collect();
        assert_eq!(reasons, [UNRECORDED_REASON, WATCHDOG_REASON]);
        assert!(newest_explained_stop(&stops).is_some());
        // A crash after the watchdog restart is the newest stop and is not explained.
        journal_record_start_at(&path, 13, at(60));
        let stops = stops_from_journal(&read_journal_records(&path));
        assert_eq!(stops.last().unwrap().reason, UNRECORDED_REASON);
        assert!(newest_explained_stop(&stops).is_none());
        // A deploy drain is explained too.
        let drain = scratch("drain-explained");
        journal_record_start_at(&drain, 10, at(0));
        journal_record_stop_at(&drain, 10, ANNOUNCED_REASON, Vec::new(), at(5));
        journal_record_start_at(&drain, 11, at(6));
        assert!(
            newest_explained_stop(&stops_from_journal(&read_journal_records(&drain))).is_some()
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let _ = std::fs::remove_dir_all(drain.parent().unwrap());
    }

    #[test]
    fn the_journal_is_trimmed_and_ignores_malformed_lines() {
        let path = scratch("trim");
        std::fs::write(&path, "not json\n{\"event\":\"mystery\"}\n").unwrap();
        for pid in 0..(MAX_RECORDS as u32 + 10) {
            journal_record_start_at(&path, pid, at(i64::from(pid)));
        }
        let records = read_journal_records(&path);
        assert_eq!(records.len(), MAX_RECORDS);
        assert!(matches!(
            records.last(),
            Some(JournalRecord::Start { pid, .. }) if *pid == MAX_RECORDS as u32 + 9
        ));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// #9224: the journal says a restart nobody ordered happened, and names it.
    #[test]
    fn a_watchdog_stop_names_the_restart_and_the_start_that_followed_it() {
        let restart_id = "688567d6-6ace-4cef-a9b6-2e4328ec8f0b";
        let records = [
            start_record(10, at(0)),
            JournalRecord::Stop {
                pid: 10,
                at: journal_stamp(at(20)),
                reason: WATCHDOG_REASON.into(),
                active: Vec::new(),
                detail: Some(format!(
                    "restart_id={restart_id} failed_probes=rpc_timeout,scheduler_tick_stale"
                )),
            },
            start_record(11, at(21)),
        ];
        let restart = watchdog_restart_from_journal(&records).expect("a watchdog restart");
        assert_eq!(restart.restart_id, restart_id);
        assert_eq!(restart.failed_probes, "rpc_timeout,scheduler_tick_stale");
        assert_eq!(restart.stopped_at, at(20));
        assert_eq!(restart.restarted_at, Some(at(21)));
        assert_eq!(restart.build, None);
    }

    /// #9224: only a watchdog stop is a condition here; a deploy drain, a clean or unrecorded stop and an unknown reason report nothing.
    #[test]
    fn a_deploy_drain_a_clean_stop_and_an_unknown_reason_are_no_watchdog_restart_9224() {
        let watchdog_detail = Some("restart_id=abc123 failed_probes=rpc_timeout".to_owned());
        for reason in [
            ANNOUNCED_REASON,
            "ctrl_c",
            "sigterm",
            UNRECORDED_REASON,
            HOST_REBOOT_REASON,
            "mystery",
        ] {
            let records = [
                start_record(10, at(0)),
                JournalRecord::Stop {
                    pid: 10,
                    at: journal_stamp(at(20)),
                    reason: reason.into(),
                    active: Vec::new(),
                    detail: watchdog_detail.clone(),
                },
                start_record(11, at(21)),
            ];
            assert_eq!(
                watchdog_restart_from_journal(&records),
                None,
                "{reason} is not a watchdog restart"
            );
        }
        // #9224: a stop with no record before the next start is not a watchdog restart.
        let lost = [start_record(10, at(0)), start_record(11, at(20))];
        assert_eq!(watchdog_restart_from_journal(&lost), None);
        assert_eq!(watchdog_restart_from_journal(&[]), None);
    }

    /// #9224: a missing, cut-off or detail-less lifecycle file is quiet rather than an error, so it never stops the other conditions.
    #[test]
    fn a_missing_or_cut_off_journal_reports_no_restart_9224() {
        let path = scratch("cut-off");
        assert_eq!(
            watchdog_restart_from_journal(&read_journal_records(&path)),
            None
        );
        let text = format!(
            "{}\n{}",
            serde_json::to_string(&start_record(10, at(0))).unwrap(),
            // #9224: a half-written line, as a crash during an append leaves it.
            r#"{"event":"stop","pid":10,"at":"2026-10-21T00:20:00.000000000Z","reason":"watch"#
        );
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            watchdog_restart_from_journal(&read_journal_records(&path)),
            None
        );
        // #9224: a watchdog stop whose detail names no restart id is not a report.
        let no_id = format!(
            "{}\n{}\n{}",
            serde_json::to_string(&start_record(10, at(0))).unwrap(),
            serde_json::to_string(&JournalRecord::Stop {
                pid: 10,
                at: journal_stamp(at(20)),
                reason: WATCHDOG_REASON.into(),
                active: Vec::new(),
                detail: Some("corrupt".into()),
            })
            .unwrap(),
            serde_json::to_string(&start_record(11, at(21))).unwrap(),
        );
        std::fs::write(&path, no_id).unwrap();
        assert_eq!(
            watchdog_restart_from_journal(&read_journal_records(&path)),
            None
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// #9224: the recorder names the build that came back, and stays empty without an initialised journal.
    #[test]
    fn the_recorded_restart_names_the_build_that_came_back_9224() {
        assert_eq!(watchdog_restart_recorded(Some("abc1234")), None);
    }

    /// #9224: the newest stop decides; a deploy drain after a watchdog restart means the daemon running now was stopped by the deploy, and a watchdog stop after a drain is the condition.
    #[test]
    fn the_newest_stop_decides_which_restart_this_is_9224() {
        let watchdog_stop = |pid: u32, stopped: DateTime<Utc>, id: &str| JournalRecord::Stop {
            pid,
            at: journal_stamp(stopped),
            reason: WATCHDOG_REASON.into(),
            active: Vec::new(),
            detail: Some(format!("restart_id={id} failed_probes=rpc_timeout")),
        };
        let drained_first = [
            start_record(10, at(0)),
            JournalRecord::Stop {
                pid: 10,
                at: journal_stamp(at(20)),
                reason: ANNOUNCED_REASON.into(),
                active: Vec::new(),
                detail: None,
            },
            start_record(11, at(21)),
            watchdog_stop(11, at(40), "bbbb2222-0000-4000-8000-000000000002"),
            start_record(12, at(41)),
        ];
        let restart = watchdog_restart_from_journal(&drained_first).expect("the watchdog restart");
        assert_eq!(restart.restart_id, "bbbb2222-0000-4000-8000-000000000002");
        assert_eq!(restart.restarted_at, Some(at(41)));
        let watchdog_first = [
            start_record(10, at(0)),
            watchdog_stop(10, at(20), "aaaa1111-0000-4000-8000-000000000001"),
            start_record(11, at(21)),
            JournalRecord::Stop {
                pid: 11,
                at: journal_stamp(at(60)),
                reason: ANNOUNCED_REASON.into(),
                active: Vec::new(),
                detail: None,
            },
            start_record(12, at(61)),
        ];
        assert_eq!(
            watchdog_restart_from_journal(&watchdog_first),
            None,
            "the newest stop was an operator deploy drain"
        );
    }

    #[test]
    fn nothing_is_read_without_an_initialised_journal() {
        // The journal path is process-global and `main` alone sets it.
        assert!(journal_stops().is_empty());
    }

    const LATE: i64 = rsi_common::health_anomaly::DAEMON_LATE_START_SECS;

    fn start_record(pid: u32, when: DateTime<Utc>) -> JournalRecord {
        JournalRecord::Start {
            pid,
            at: journal_stamp(when),
            boot_id: None,
        }
    }

    #[test]
    fn proc_stat_btime_is_parsed_and_junk_is_refused() {
        let text = "cpu  1 2 3\nbtime 1790000000\nprocesses 5\n";
        assert_eq!(
            parse_proc_stat_btime(text),
            DateTime::from_timestamp(1_790_000_000, 0)
        );
        assert_eq!(parse_proc_stat_btime("cpu 1\n"), None);
        assert_eq!(parse_proc_stat_btime("btime soon\n"), None);
    }

    #[test]
    fn the_first_start_of_a_boot_more_than_five_minutes_late_is_a_late_start() {
        let booted = at(0);
        let started = at(6);
        let late = late_start(&[], HostBoot::At(booted), started, LATE).expect("late");
        assert_eq!(late.lag_secs, 360);
        assert_eq!(late.booted_at, booted);
        assert_eq!(late.started_at, started);
    }

    #[test]
    fn a_start_within_five_minutes_of_boot_is_quiet() {
        assert_eq!(late_start(&[], HostBoot::At(at(0)), at(5), LATE), None);
        assert_eq!(late_start(&[], HostBoot::At(at(0)), at(1), LATE), None);
    }

    #[test]
    fn an_ordinary_restart_long_after_boot_is_quiet() {
        // A daemon started shortly after the boot and was restarted hours later.
        let records = [start_record(10, at(1)), start_record(11, at(600))];
        assert_eq!(
            late_start(&records, HostBoot::At(at(0)), at(900), LATE),
            None
        );
    }

    #[test]
    fn a_stop_record_since_boot_also_proves_a_daemon_ran() {
        let records = [JournalRecord::Stop {
            pid: 10,
            at: journal_stamp(at(30)),
            reason: "ctrl_c".into(),
            active: Vec::new(),
            detail: None,
        }];
        assert_eq!(
            late_start(&records, HostBoot::At(at(0)), at(60), LATE),
            None
        );
    }

    #[test]
    fn a_prior_boots_records_do_not_hide_a_late_start() {
        // Records from before this boot belong to the previous episode.
        let records = [start_record(10, at(-600)), start_record(11, at(-300))];
        let late = late_start(&records, HostBoot::At(at(0)), at(10), LATE);
        assert_eq!(late.map(|late| late.lag_secs), Some(600));
    }

    #[test]
    fn an_unsupported_or_unreadable_boot_source_raises_nothing() {
        assert_eq!(late_start(&[], HostBoot::Unsupported, at(600), LATE), None);
        assert_eq!(late_start(&[], HostBoot::Unreadable, at(600), LATE), None);
    }

    #[test]
    fn one_boot_is_one_episode_across_restarts() {
        // Journal replay: the first start is late, the restart that follows is not.
        let path = scratch("episode");
        let booted = HostBoot::At(at(0));
        let first = late_start(&read_journal_records(&path), booted, at(10), LATE);
        assert!(first.is_some());
        journal_record_start_at(&path, 10, at(10));
        let second = late_start(&read_journal_records(&path), booted, at(120), LATE);
        assert_eq!(second, None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_live_host_reports_a_boot_instant_in_the_past() {
        let HostBoot::At(booted) = host_boot() else {
            panic!("linux reads /proc/stat");
        };
        assert!(booted < Utc::now());
    }
}

#[cfg(test)]
mod host_reboot_tests_8103 {
    use super::*;

    const BOOT_A: &str = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";
    const BOOT_B: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-30T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::minutes(minutes)
    }

    fn start(pid: u32, minutes: i64, boot: Option<&str>) -> JournalRecord {
        JournalRecord::Start {
            pid,
            at: journal_stamp(at(minutes)),
            boot_id: boot.map(str::to_owned),
        }
    }

    fn stop(pid: u32, minutes: i64, reason: &str) -> JournalRecord {
        JournalRecord::Stop {
            pid,
            at: journal_stamp(at(minutes)),
            reason: reason.to_owned(),
            active: Vec::new(),
            detail: None,
        }
    }

    #[test]
    fn a_boot_id_change_with_no_stop_record_is_an_unclean_host_reboot() {
        let stops = stops_from_journal(&[start(10, 0, Some(BOOT_A)), start(11, 1, Some(BOOT_B))]);
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].reason, HOST_REBOOT_UNCLEAN_REASON);
        assert!(stops[0].is_host_reboot());
        assert!(!stops[0].is_announced_stop());
    }

    #[test]
    fn a_boot_id_change_after_a_recorded_stop_is_a_host_reboot_keeping_the_recorded_reason() {
        let stops = stops_from_journal(&[
            start(10, 0, Some(BOOT_A)),
            stop(10, 5, "sigterm"),
            start(11, 6, Some(BOOT_B)),
        ]);
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].reason, HOST_REBOOT_REASON);
        assert_eq!(stops[0].detail.as_deref(), Some("recorded_reason=sigterm"));
        assert!(stops[0].is_host_reboot());
    }

    #[test]
    fn the_same_boot_id_or_a_missing_one_keeps_the_stop_unrecorded() {
        let same = stops_from_journal(&[start(10, 0, Some(BOOT_A)), start(11, 1, Some(BOOT_A))]);
        assert_eq!(same[0].reason, UNRECORDED_REASON);
        let legacy = stops_from_journal(&[start(10, 0, None), start(11, 1, Some(BOOT_B))]);
        assert_eq!(legacy[0].reason, UNRECORDED_REASON);
        let recorded = stops_from_journal(&[
            start(10, 0, Some(BOOT_A)),
            stop(10, 5, "sigterm"),
            start(11, 6, Some(BOOT_A)),
        ]);
        assert_eq!(recorded[0].reason, "sigterm");
        assert_eq!(recorded[0].detail, None);
    }

    #[test]
    fn an_announced_drain_stays_announced_across_a_boot_id_change() {
        let stops = stops_from_journal(&[
            start(10, 0, Some(BOOT_A)),
            stop(10, 5, ANNOUNCED_REASON),
            start(11, 6, Some(BOOT_B)),
        ]);
        assert_eq!(stops[0].reason, ANNOUNCED_REASON);
        assert!(stops[0].is_announced_stop());
    }

    #[test]
    fn the_boot_id_survives_the_journal_and_an_old_start_line_still_parses() {
        let line = serde_json::to_string(&start(1, 0, Some(BOOT_A))).unwrap();
        assert!(line.contains(BOOT_A), "{line}");
        let old = r#"{"event":"start","pid":7,"at":"2026-11-30T00:00:00Z"}"#;
        assert_eq!(
            parse_journal_records(old),
            vec![JournalRecord::Start {
                pid: 7,
                at: "2026-11-30T00:00:00Z".to_owned(),
                boot_id: None,
            }]
        );
        let none = serde_json::to_string(&start(1, 0, None)).unwrap();
        assert!(!none.contains("boot_id"), "{none}");
    }

    #[test]
    fn a_boot_id_is_parsed_and_junk_is_refused() {
        assert_eq!(
            parse_boot_id(&format!("{BOOT_A}\n")).as_deref(),
            Some(BOOT_A)
        );
        assert_eq!(parse_boot_id(""), None);
        assert_eq!(parse_boot_id("not a boot id"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_live_linux_host_reports_a_boot_id() {
        assert!(host_boot_id().is_some());
    }
}
