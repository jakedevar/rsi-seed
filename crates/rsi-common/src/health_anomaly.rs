//! `when.health_anomaly` (#2747): one daemon-evaluated predicate that replaces
//! a manager's hourly "safety net" model turn.
//!
//! The daemon checks the same facts a safety-net turn used to read (the PM
//! slot, context fill against the rotation threshold, blocked or overrun
//! topology work, host disk and temperature, provider faults, a red rolling QA
//! with no Issue) on a timer, with no model call. It resumes the owner once,
//! carrying one typed line per condition (`kind` and `subject`), only when an
//! anomaly holds. The thresholds are daemon settings (`health_disk_used_pct`,
//! `health_thermal_c`, `health_stuck_minutes`; operator RPC and TUI Settings).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Shape: subject `<project id>:<refusal code>` (a seat with a refused root succession, #2667), whatever the seat's run state (#8761).
pub const KIND_PM_SEAT_BLOCKED: &str = "pm_seat_succession_blocked";
/// Shape: subject `<pm session id>`, raised when the peak fill of the seat's current or last completed turn is at or above `rotation_threshold_pct` with no succession under way (#8761).
pub const KIND_PM_CONTEXT_FULL: &str = "pm_context_over_threshold";
/// A topology execution has been `blocked` for longer than
/// `health_stuck_minutes`. Subject: the execution id.
pub const KIND_EXECUTION_BLOCKED: &str = "topology_execution_blocked";
/// A node attempt is still `running` past its execution's wall limit
/// (`deadline_at`) by more than `health_stuck_minutes`. Subject: attempt id.
pub const KIND_ATTEMPT_PAST_WALL_LIMIT: &str = "node_attempt_past_wall_limit";
/// #1074: a `reserved` node held for admission longer than `health_stuck_minutes`.
/// Shape: subject `<attempt id>`, or `<project id>:build_heavy_cap` while no cap slot moves.
pub const KIND_NODE_HELD: &str = "topology_node_held";
/// The hub root filesystem is at or above `health_disk_used_pct`. Subject: `/`.
pub const KIND_HUB_DISK_HIGH: &str = "hub_disk_high";
/// The hub root filesystem is critical: use at or above [`CRITICAL_DISK_USED_PCT`]
/// or free space below [`CRITICAL_DISK_FREE_GIB`]. A separate kind, so an
/// `ignore` of the warm [`KIND_HUB_DISK_HIGH`] key never hides it (hub #3634).
/// It replaces the warm line while it holds. Subject: `/`.
pub const KIND_HUB_DISK_CRITICAL: &str = "hub_disk_critical";
/// This satellite's paired hub has stopped pulling reports. Subject: the
/// trusted hub installation id (the satellite has no registry peer for it).
pub const KIND_HUB_NOT_PULLING: &str = "hub_not_pulling";
/// A satellite is below its governor disk floor or a disk wait exceeds
/// `health_stuck_minutes`. Subject: the peer id.
pub const KIND_SATELLITE_DISK_LOW: &str = "satellite_disk_low";
/// A paired, enabled satellite has not been reachable over any link for longer
/// than `health_stuck_minutes` (#7203). Subject: the peer id, so accepting one
/// peer's outage never hides another's. The detail names the last time it was
/// reachable, its stored link state and the queued hub messages it has not received.
pub const KIND_SATELLITE_UNREACHABLE: &str = "satellite_unreachable";
/// A declared satellite project's manager seat has an empty saved launch list.
/// Subject: `<peer id>:<project id>`.
pub const KIND_SATELLITE_MANAGER_NO_LAUNCHES: &str = "satellite_manager_no_launches";
/// A paired satellite's appointed manager has Failed. Subject: the peer id.
pub const KIND_SATELLITE_MANAGER_SEAT_FAILED: &str = "satellite_manager_seat_failed";
/// The hottest CPU sensor held at or above `health_thermal_c` for
/// [`THERMAL_SUSTAIN_SECS`]. Subject: `hub`.
pub const KIND_CPU_HOT: &str = "cpu_hot";
/// The hottest CPU sensor held at or above [`CRITICAL_THERMAL_C`] for
/// [`THERMAL_SUSTAIN_SECS`]; a separate kind so an ignored warm [`KIND_CPU_HOT`]
/// never hides it (hub #3634). Replaces the warm line while it holds. Subject: `hub`.
pub const KIND_CPU_CRITICAL: &str = "cpu_critical";
/// A provider refused a model as unavailable (`model_unavailable`). Subject:
/// `<host>:<provider>:<model>` where host is `hub` or the satellite peer id.
pub const KIND_PROVIDER_MODEL_UNAVAILABLE: &str = "provider_model_unavailable";
/// A provider rejected the credential (401-class) on a launch. Subject:
/// `<host>:<provider>`.
pub const KIND_PROVIDER_AUTH_FAILURE: &str = "provider_auth_failure";
/// Three or more consecutive new launches of one provider failed within ten
/// minutes (hub #7044: every Claude launch died on a 403 for minutes while the
/// provider status stayed clean). Subject: `<host>:<provider>`.
pub const KIND_PROVIDER_LAUNCH_FAILURES: &str = "provider_launch_failures";
/// #9243: the newest full-library QA run of `rolling` is red, older than `health_stuck_minutes`, and untracked: its receipt names no existing Issue, coverage of all failures by open Issues or published fix claims is unconfirmed, and no pass proves the commit. Subject: the tested SHA.
pub const KIND_ROLLING_QA_RED: &str = "rolling_qa_red_untracked";
/// Published work has remained uncovered by full-library QA. Subject: project id.
pub const KIND_QA_GREEN_LAG: &str = "qa_green_lag";
// #7712: the cloud QA lane suspended itself; subject: the suspension reason.
pub const KIND_CLOUD_QA_LANE_SUSPENDED: &str = "cloud_qa_lane_suspended";
/// This daemon was built for a platform without sandbox build-cache reclaim
/// (the fail-closed `target_reclaim_unsupported.rs` shim: not Linux, not
/// macOS), so every reclaim pass refuses every candidate and finished workers'
/// `target/` directories are never removed automatically. Persistent while the
/// build is unsupported; never raised on Linux or macOS. Subject: `hub`.
pub const KIND_RECLAIM_UNSUPPORTED: &str = "reclaim_unsupported";
// #1543: a registered build target stopped binding to its directory and moved to a fresh generation; subject: `<conflict key>-<generation>` (it was `hub` before #1543, so a `target_identity_conflict:hub` ignore no longer matches; accept the new key instead); no action unless it persists, then check the superseded directory the detail names: once it is gone, the target's next allocation retires the marker.
pub const KIND_TARGET_IDENTITY_CONFLICT: &str = "target_identity_conflict";

/// A decision a manager may rule on has been pending longer than
/// `health_stuck_minutes` (#3240). Subject: the decision key.
pub const KIND_MANAGER_DECISION_PENDING: &str = "manager_decision_pending";

/// A manager-owned initiative's health update is overdue (#5437): its newest
/// update (else its creation) plus its cadence has passed. Subject: the
/// initiative id. Clears when the manager posts an update
/// (`AgentPostInitiativeUpdate`).
pub const KIND_INITIATIVE_UPDATE_DUE: &str = "initiative_update_due";

/// An InProgress Issue has had no live work for more than
/// [`STALLED_ISSUE_HOURS`] (#7206): by the Issue board's classification no live
/// Issue-bound worker, topology execution, queue entry, scoped_test job or
/// satellite hold, and the Issue itself untouched for that long. The detail
/// carries the label holds that keep auto-closure off and the newest landed
/// queue entry naming the Issue, so the manager can close, reopen or relaunch in
/// one pass. Clears when the Issue changes status, gains live work or is
/// updated. Subject: `<project id>:<display number>`. A project whose manager
/// policy is paused reports none (#7455); the ignore key `stalled_issue:<project
/// id>` covers every Issue of one project.
pub const KIND_STALLED_ISSUE: &str = "stalled_issue";
/// Hours an InProgress Issue may sit with no live work before
/// [`KIND_STALLED_ISSUE`] fires.
pub const STALLED_ISSUE_HOURS: i64 = 24;
/// Most [`KIND_STALLED_ISSUE`] lines one project contributes to one evaluation
/// (the longest-stalled first), so a backlog of them never crowds out other
/// conditions; each line carries the project's total.
pub const STALLED_ISSUE_MAX_PER_PROJECT: usize = 8;

/// #8773: an open Issue keeps producing handoffs and nothing of it lands. Since its first launch it has at least `health_no_increment_handoffs` final handoffs or `health_no_increment_handoff_kb` KB of handoff text, and no published queue entry names it, carries a commit of its sessions or claims it. Subject: `<project id>:<display number>`, so a later handoff keeps the accepted key. Clears when something of it lands or it closes. Standing and tracker Issues are exempt (a statement Issue is not, #9507), and a project whose manager policy is paused reports none.
pub const KIND_ISSUE_NO_INCREMENT: &str = "issue_no_increment";
/// #8773: labels of Issues that expect no source of their own, so [`KIND_ISSUE_NO_INCREMENT`] skips them.
pub const ISSUE_NO_INCREMENT_EXEMPT_LABELS: [&str; 6] = [
    "standing", "tracker", "tracking", "epic", "umbrella", "meta",
];

/// Wake-worthy manager notices undelivered for five minutes. Subject: seat id.
pub const KIND_MANAGER_NOTICE_STALLED: &str = "manager_notice_stalled";
pub const MANAGER_NOTICE_STALLED_SECS: i64 = 5 * 60;
pub const MANAGER_NOTICE_ACTIVE_EVENT_SECS: i64 = 10 * 60;

/// A manager seat has carried an operator pause for longer than
/// [`MANAGER_PAUSED_WITH_DUE_WAKES_SECS`] while the pause holds at least one of
/// its own due `resume`/`when` wakes (#6761), so a forgotten pause surfaces to the
/// parent seat. Clears when the operator messages the seat or clears the pause.
/// Subject: the seat id.
pub const KIND_MANAGER_PAUSED_WITH_DUE_WAKES: &str = "manager_paused_with_due_wakes";
pub const MANAGER_PAUSED_WITH_DUE_WAKES_SECS: i64 = 30 * 60;

// #8592: a manager's lead pause older than an hour whose paused lead is over or replaced; subject: Epic id.
pub const KIND_LEAD_PAUSE_OUTLIVED_LEAD: &str = "lead_pause_outlived_lead";
pub const LEAD_PAUSE_OUTLIVED_LEAD_SECS: i64 = 60 * 60;

/// A project manager seat has used at least `CREATION_CAP_WARN_PCT` (80%) of
/// one of its own creation caps (`max_created_sessions`,
/// `max_created_containers`), counted as its `manager_v2_creation_limit`
/// refusal counts it (#206). Subject: `<project_id>:<cap_field>`.
pub const KIND_MANAGER_CREATION_CAP_NEAR: &str = "manager_creation_cap_near";

/// A local helper-LLM endpoint (titles, summaries, observation extraction,
/// prompt compile) is not listening, so its circuit breaker is open (#261).
/// The detail names the purpose, the setting key, the model and the fix.
/// Clears by itself once a probe gets an answer. Subject: the endpoint
/// (`localhost:<port>`).
pub const KIND_HELPER_LLM_UNREACHABLE: &str = "helper_llm_unreachable";

/// The hub is short of memory before the OOM killer acts (hub #3629, #4290).
/// Judged on stall and available RAM, never on swap occupancy alone:
/// `MemAvailable` below [`MEMORY_HIGH_AVAILABLE_FRACTION`] of the governor's
/// `governor_min_avail_mem_gb` floor; memory PSI `some`/`full` avg60 at or above
/// [`MEMORY_HIGH_PSI_SOME_AVG60`] / [`MEMORY_HIGH_PSI_FULL_AVG60`]; or swap use at
/// or above [`MEMORY_HIGH_SWAP_USED_PCT`] while `MemAvailable` is also below the
/// full floor. Old pages parked in swap (even a full swap) with ample
/// `MemAvailable` and no stall are not pressure; swap shows only as detail.
/// No new setting: the floor is the operator's existing one (0 turns the
/// available arms off). Subject: `hub`.
pub const KIND_HUB_MEMORY_HIGH: &str = "hub_memory_high";

/// [`KIND_HUB_MEMORY_HIGH`] fires when `MemAvailable` is below this fraction of
/// the governor floor.
pub const MEMORY_HIGH_AVAILABLE_FRACTION: f64 = 0.5;
/// [`KIND_HUB_MEMORY_HIGH`] fires when swap use reaches this percentage and
/// `MemAvailable` is also below the governor floor.
pub const MEMORY_HIGH_SWAP_USED_PCT: f64 = 80.0;
/// [`KIND_HUB_MEMORY_HIGH`] fires when memory PSI `some` avg60 (percent of time
/// some task stalled on memory) reaches this.
pub const MEMORY_HIGH_PSI_SOME_AVG60: f64 = 20.0;
/// [`KIND_HUB_MEMORY_HIGH`] fires when memory PSI `full` avg60 (all tasks
/// stalled) reaches this.
pub const MEMORY_HIGH_PSI_FULL_AVG60: f64 = 10.0;

/// The daemon stopped without announcing it (anything but an operator deploy
/// drain: a SIGINT, a SIGTERM, a crash) at least [`RESTART_LOOP_STOPS`] times
/// within [`RESTART_LOOP_WINDOW_SECS`] (#3480). The detail lists each stop's
/// time, uptime, reason and the lander entries and job units active at the stop.
/// Subject: `hub:<time of the first stop of the current run>` (a run is stops
/// each within [`RESTART_LOOP_WINDOW_SECS`] of the previous one), never the
/// newest stop, so an `ignore`d loop stays ignored while it persists and a new
/// loop after a quiet period is heard (#6176).
pub const KIND_DAEMON_RESTART_LOOP: &str = "daemon_restart_loop";

/// #9224: a restart nobody ordered (the newest lifecycle-journal stop has reason `watchdog`), subject `<host>:<restart id>` (`hub` or the satellite peer id), so an acknowledged restart stays quiet and the next one is heard; a drain, a clean stop and an unknown reason are not conditions.
pub const KIND_DAEMON_WATCHDOG_RESTART: &str = "daemon_watchdog_restart";

/// The supervisor has spent its restart budget (#3492): deploys, watchdog
/// exits and unannounced signal stops share ONE budget of
/// `deploy_restarts_per_hour + 1` restarts per hour, and the restarts it
/// published fill it (or it is backing off now, with no daemon on purpose).
/// Deploys are refused until the oldest restart leaves the window, and the
/// next crash restart waits the budget out. Clears by itself when the window
/// frees. Subject: `hub:<first restart of the current run, unix seconds>` (or
/// `hub` when only a back-off is recorded), never the newest restart, so an
/// `ignore`d key still matches while restarts continue (#6176).
pub const KIND_SUPERVISOR_RESTART_BUDGET: &str = "supervisor_restart_budget";

/// The shared git repository's object store has grown past the daemon's
/// maintenance thresholds (#677, hub #4079): at least
/// [`REPO_LOOSE_OBJECTS_HIGH`] loose objects or [`REPO_PACKS_HIGH`] packs in
/// the worst live repository, as the daemon's own `git count-objects -v`
/// measured it. No new setting: the thresholds are fixed. Clears by itself once
/// a maintenance pass packs the objects. Subject: `shared_repo`.
pub const KIND_REPO_OBJECTS_HIGH: &str = "repo_objects_high";

/// This daemon started with watchdog restart evidence it could not read or
/// record (#5035): the data directory could not be listed, a sidecar is
/// unreadable or not a regular file, or a recovery decision could not be
/// committed. Startup went on regardless, and restore resumed the stopped
/// daemon's turns rather than failing them, but the retained sidecars are
/// retried (and may resume turns again) on every start until repaired. Held
/// for the life of the process. The detail names each path and error.
/// Subject: `hub:<daemon start time>`, so a later degraded start is heard
/// again after an `ignore`.
pub const KIND_WATCHDOG_IMPORT_DEGRADED: &str = "watchdog_import_degraded";

/// rsid started more than [`DAEMON_LATE_START_SECS`] after the host booted, and
/// no earlier daemon ran since that boot (hub #4895): the daemon was down for
/// the first minutes of the boot (a failed or late service start). An ordinary
/// restart long after boot is not a late start: only the first start of a boot
/// qualifies, so one boot is one episode. The detail names the boot time, the
/// start time and the lag. Subject: `hub:<daemon start time>`.
pub const KIND_DAEMON_LATE_START: &str = "daemon_late_start";

/// hub #6613: `worker_fs_isolation` is not `off` and the worker filesystem
/// fence is unsupported on this host, its canary is red, or an `enforce`
/// launch was refused since the last green canary (decision D1: a refusal is
/// never silent). The detail names the state, the typed reason and
/// `GetWorkerIsolationStatus`. Subject: `hub:<state>`.
pub const KIND_WORKER_FS_ISOLATION_DEGRADED: &str = "worker_fs_isolation_degraded";

/// hub #7223: a provider usage-limit hold (#572, #6860) is engaged, so every
/// automated continuation on that provider account is held until its reset. It
/// is ONE fleet-wide condition per provider, never one per held session, and it
/// is distinct from [`KIND_PROVIDER_WINDOW_PROJECTED_EXHAUSTION`], which only
/// projects. Subject: `hub:<provider>`. Detail: the reset time, the effect and
/// the account-switch steps; no account identity.
pub const KIND_PROVIDER_USAGE_HOLD: &str = "provider_usage_hold";

/// #9137: a model that sessions launched on the generic 128,000-token context window; subject `<provider>:<model>`.
pub const KIND_CONTEXT_WINDOW_FALLBACK: &str = "context_window_fallback";

/// #7942: every queue lane waits on a docs turn whose inherited lander is unproven; subject `<entry id>`.
pub const KIND_QUEUE_HELD_INHERITED_LANDER: &str = "queue_held_inherited_lander";

/// #9140: this start skipped recovery of unfinished source-worktree settlements (the orphan candidate scan or the process proof failed), so their sessions stay fenced and unarchivable. Held until a later recovery proof passes. Subject: `hub:<skip time>`; the detail names the reason.
pub const KIND_SETTLEMENT_RECOVERY_SKIPPED: &str = "settlement_recovery_skipped";

/// #9140: a source-worktree settlement item is in recovery_required, its sandbox root is gone, and the kept branch ref cannot prove the work is held, so the journal fences its session archive for good. Subject: `<run id>:<session id>`; the detail names the reason and the next step for a person.
pub const KIND_SETTLEMENT_ITEM_UNRECOVERABLE: &str = "settlement_item_unrecoverable";

/// #9138: a `dispatch:auto` Issue untouched for a day that the dispatcher never starts; subject `<project id>:<display number>`.
pub const KIND_DISPATCH_AUTO_UNSTARTABLE: &str = "dispatch_auto_unstartable";
pub const KIND_DISPATCH_SCOPE_PAUSED: &str = "scope_paused";
pub const DISPATCH_AUTO_UNSTARTABLE_HOURS: i64 = 24;
pub const DISPATCH_AUTO_UNSTARTABLE_MAX_PER_PROJECT: usize = 8;

/// #9429: a `source_not_landed` hold on one cited commit that outlasts [`DISPATCH_SOURCE_NOT_LANDED_SECS`]; subject `<project id>:<display number>:<commit>`.
pub const KIND_DISPATCH_SOURCE_NOT_LANDED: &str = "dispatch_source_not_landed";
pub const DISPATCH_SOURCE_NOT_LANDED_SECS: i64 = 3600;

/// #6868: the hub's external report sync found Issues on the report repository
/// that are not `rsi report-issue` reports, numbered above the previous pass's
/// high-water mark (a direct-write mirror burst). Counts only: the detail never
/// carries a title, body or project name. Held for
/// [`EXTERNAL_REPORT_GROWTH_HOLD_SECS`] after the growing pass; raised only for
/// seats that watch the project the reports are filed into. Subject:
/// `hub:<high-water Issue number>`, so a later burst is heard after an `ignore`.
pub const KIND_EXTERNAL_REPORT_NON_TEMPLATE: &str = "external_report_non_template_growth";

// #9449: a public report mirror closed without landing, wontfix, duplicate or already_satisfied evidence is held instead of closing as not planned; subject `<project id>:<mirror display number>`.
pub const KIND_EXTERNAL_REPORT_CLOSURE_HELD: &str = "external_report_closure_held";

/// How long [`KIND_EXTERNAL_REPORT_NON_TEMPLATE`] stays raised after growth.
pub const EXTERNAL_REPORT_GROWTH_HOLD_SECS: i64 = 24 * 60 * 60;

/// [`KIND_DAEMON_LATE_START`] fires when the first daemon start of a boot is
/// later than this many seconds after the host booted.
pub const DAEMON_LATE_START_SECS: i64 = 300;

/// [`KIND_REPO_OBJECTS_HIGH`] fires at this many loose objects.
pub const REPO_LOOSE_OBJECTS_HIGH: u64 = 50_000;
/// [`KIND_REPO_OBJECTS_HIGH`] fires at this many packs.
pub const REPO_PACKS_HIGH: u64 = 300;

/// A plan window will exhaust before its reset at the observed average burn.
/// Subject: `<provider>:<window>:<reset epoch>`. An ignore key with the epoch
/// (one episode) or without it (`<provider>:<window>`, every episode) accepts it.
pub const KIND_PROVIDER_WINDOW_PROJECTED_EXHAUSTION: &str = "provider_window_projected_exhaustion";

/// `health_provider_window_used_pct`: minimum utilization before projecting;
/// 0 disables this condition, otherwise 1..=100 (default 70).
pub const HEALTH_PROVIDER_WINDOW_USED_PCT_DEFAULT: u32 = 70;

/// Every kind, for docs and the closed-set tests.
/// Infer the length so parallel additions do not conflict on a manual count.
pub const ALL_KINDS: &[&str] = &[
    KIND_PM_SEAT_BLOCKED,
    KIND_PM_CONTEXT_FULL,
    KIND_EXECUTION_BLOCKED,
    KIND_ATTEMPT_PAST_WALL_LIMIT,
    KIND_NODE_HELD,
    KIND_HUB_DISK_HIGH,
    KIND_HUB_DISK_CRITICAL,
    KIND_HUB_NOT_PULLING,
    KIND_SATELLITE_DISK_LOW,
    KIND_SATELLITE_UNREACHABLE,
    KIND_SATELLITE_MANAGER_NO_LAUNCHES,
    KIND_SATELLITE_MANAGER_SEAT_FAILED,
    KIND_CPU_HOT,
    KIND_CPU_CRITICAL,
    KIND_PROVIDER_MODEL_UNAVAILABLE,
    KIND_PROVIDER_AUTH_FAILURE,
    KIND_PROVIDER_LAUNCH_FAILURES,
    KIND_ROLLING_QA_RED,
    KIND_QA_GREEN_LAG,
    KIND_CLOUD_QA_LANE_SUSPENDED,
    KIND_RECLAIM_UNSUPPORTED,
    KIND_TARGET_IDENTITY_CONFLICT,
    KIND_MANAGER_DECISION_PENDING,
    KIND_INITIATIVE_UPDATE_DUE,
    KIND_STALLED_ISSUE,
    KIND_ISSUE_NO_INCREMENT,
    KIND_MANAGER_NOTICE_STALLED,
    KIND_MANAGER_PAUSED_WITH_DUE_WAKES,
    KIND_LEAD_PAUSE_OUTLIVED_LEAD,
    KIND_MANAGER_CREATION_CAP_NEAR,
    KIND_HELPER_LLM_UNREACHABLE,
    KIND_HUB_MEMORY_HIGH,
    KIND_DAEMON_RESTART_LOOP,
    KIND_DAEMON_WATCHDOG_RESTART,
    KIND_SUPERVISOR_RESTART_BUDGET,
    KIND_PROVIDER_WINDOW_PROJECTED_EXHAUSTION,
    KIND_REPO_OBJECTS_HIGH,
    KIND_WATCHDOG_IMPORT_DEGRADED,
    KIND_DAEMON_LATE_START,
    KIND_WORKER_FS_ISOLATION_DEGRADED,
    KIND_EXTERNAL_REPORT_NON_TEMPLATE,
    KIND_EXTERNAL_REPORT_CLOSURE_HELD,
    KIND_PROVIDER_USAGE_HOLD,
    KIND_QUEUE_HELD_INHERITED_LANDER,
    KIND_SETTLEMENT_RECOVERY_SKIPPED,
    KIND_SETTLEMENT_ITEM_UNRECOVERABLE,
    KIND_DISPATCH_AUTO_UNSTARTABLE,
    KIND_DISPATCH_SCOPE_PAUSED,
    KIND_DISPATCH_SOURCE_NOT_LANDED,
    KIND_CONTEXT_WINDOW_FALLBACK,
];

/// Critical severity (hub #3634): root disk use at or above this percent, or
/// free space below [`CRITICAL_DISK_FREE_GIB`], raises [`KIND_HUB_DISK_CRITICAL`]
/// even when the warm key is ignored. Only while the warm disk check is on.
pub const CRITICAL_DISK_USED_PCT: f64 = 97.0;
pub const CRITICAL_DISK_FREE_GIB: f64 = 20.0;
/// Hysteresis for the warm [`KIND_HUB_DISK_HIGH`] line (hub #4301): once it has
/// fired for a manager, the episode stays open until use falls this many
/// percentage points below `health_disk_used_pct` (90% fires, below 87%
/// clears), so a hub hovering at the line wakes the seat once per episode, not
/// once per crossing. The critical kind is never latched.
pub const DISK_WARM_CLEAR_MARGIN_PCT: f64 = 3.0;
/// An episode that never clears is announced again after this long, so a
/// disk parked between the clear and fire lines is not silent forever.
pub const DISK_WARM_RENOTIFY_SECS: i64 = 6 * 60 * 60;
/// Sustained CPU temperature (C) that raises [`KIND_CPU_CRITICAL`]. Only while
/// the warm thermal check is on.
pub const CRITICAL_THERMAL_C: f64 = 92.0;

/// How long the CPU must stay hot before [`KIND_CPU_HOT`] fires ("sustained").
pub const THERMAL_SUSTAIN_SECS: i64 = 180;
/// Unannounced daemon stops within [`RESTART_LOOP_WINDOW_SECS`] that make
/// [`KIND_DAEMON_RESTART_LOOP`] fire.
pub const RESTART_LOOP_STOPS: usize = 3;
/// The window those stops are counted in (2 h).
pub const RESTART_LOOP_WINDOW_SECS: i64 = 7200;
/// Most stops one [`KIND_DAEMON_RESTART_LOOP`] detail lists (the newest).
pub const RESTART_LOOP_MAX_LISTED: usize = 6;
/// How long a PM seat may sit at or above its rotation threshold with no
/// succession queued before [`KIND_PM_CONTEXT_FULL`] fires: the daemon's own
/// rotation gets this long to act first.
pub const CONTEXT_FULL_GRACE_SECS: i64 = 600;
/// The daemon evaluates a pending `health_anomaly` predicate this often.
pub const HEALTH_POLL_SECS: i64 = 60;
/// Satellite-side hub link deadline, independent of blocked-work thresholds.
pub const HUB_PULL_STALE_SECS: i64 = 15 * 60;
/// Most condition lines one wake message carries.
pub const HEALTH_MAX_CONDITIONS: usize = 24;
/// Most `ignore` keys one predicate may carry, and the longest key.
pub const HEALTH_MAX_IGNORE: usize = 256;
pub const HEALTH_MAX_IGNORE_KEY_BYTES: usize = 200;

/// `health_disk_used_pct`: hub root filesystem use (percent) at or above which
/// the predicate fires. 0 turns the disk condition off.
pub const HEALTH_DISK_USED_PCT_DEFAULT: u32 = 90;
pub const HEALTH_DISK_USED_PCT_MIN: u32 = 50;
pub const HEALTH_DISK_USED_PCT_MAX: u32 = 99;
/// `health_thermal_c`: sustained CPU temperature (C) that fires; 0 off.
pub const HEALTH_THERMAL_C_DEFAULT: u32 = 80;
pub const HEALTH_THERMAL_C_MIN: u32 = 60;
pub const HEALTH_THERMAL_C_MAX: u32 = 110;
/// `health_stuck_minutes`: how long work may sit blocked, overrun its wall
/// limit or leave a red QA untracked before the predicate fires; 0 off.
pub const HEALTH_STUCK_MINUTES_DEFAULT: u32 = 30;
pub const HEALTH_STUCK_MINUTES_MIN: u32 = 5;
pub const HEALTH_STUCK_MINUTES_MAX: u32 = 720;
/// Hours an uncovered publication may age; zero disables the alert.
pub const HEALTH_QA_LAG_HOURS_DEFAULT: u32 = 6;
pub const HEALTH_QA_LAG_HOURS_MAX: u32 = 720;
/// #8773: `health_no_increment_handoffs`, the final handoffs an Issue may collect with nothing landed before [`KIND_ISSUE_NO_INCREMENT`] fires; 0 turns this arm off.
pub const HEALTH_NO_INCREMENT_HANDOFFS_DEFAULT: u32 = 3;
pub const HEALTH_NO_INCREMENT_HANDOFFS_MIN: u32 = 2;
pub const HEALTH_NO_INCREMENT_HANDOFFS_MAX: u32 = 100;
/// #8773: `health_no_increment_handoff_kb`, the KB (1024 bytes) of handoff text an Issue may collect with nothing landed before [`KIND_ISSUE_NO_INCREMENT`] fires; 0 turns this arm off.
pub const HEALTH_NO_INCREMENT_HANDOFF_KB_DEFAULT: u32 = 64;
pub const HEALTH_NO_INCREMENT_HANDOFF_KB_MIN: u32 = 8;
pub const HEALTH_NO_INCREMENT_HANDOFF_KB_MAX: u32 = 4096;

/// One typed anomaly: what is wrong and which object it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthCondition {
    /// One of the `KIND_*` constants.
    pub kind: &'static str,
    /// The id (or `host:name`) the condition is about.
    pub subject: String,
    /// Short human detail; never a secret or a path.
    pub detail: String,
}

impl HealthCondition {
    #[must_use]
    pub fn new(kind: &'static str, subject: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            kind,
            subject: subject.into(),
            detail: detail.into(),
        }
    }

    /// The dedupe/ignore key: `kind:subject`.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}:{}", self.kind, self.subject)
    }

    /// The wake-message line: the exact `ignore` key and the detail as
    /// separate fields, so the end of the subject is never a guess (#3032).
    /// The detail is quoted with escapes, so it cannot run into the key.
    #[must_use]
    pub fn line(&self) -> String {
        format!(
            "- condition={} subject={} ignore_key={} detail={:?}",
            self.kind,
            self.subject,
            self.key(),
            self.detail
        )
    }
}

/// The `when.health_anomaly` payload. `ignore` lists `kind:subject` keys the
/// owner has already seen and accepts (a persisting condition would otherwise
/// fire again on every re-arm). `project` is filled by the daemon at arm time
/// from the caller's seat (a PM watches its own `project`); a client-supplied
/// `project` or `projects` is overwritten. A portfolio seat stores no list: every
/// evaluation observes exactly the projects its grant covers then (#2788,
/// #3524), so a narrowed or revoked grant narrows what the wake reports and a
/// widened one widens it without a re-arm. `projects` survives only for wakes
/// armed before #3524, and evaluation ignores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HealthAnomalySpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<Uuid>,
}

impl HealthAnomalySpec {
    /// Bounded `ignore` list of well-formed `kind:subject` keys.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.ignore.len() <= HEALTH_MAX_IGNORE
            && self.ignore.iter().all(|key| {
                !key.is_empty()
                    && key.len() <= HEALTH_MAX_IGNORE_KEY_BYTES
                    && !key.chars().any(char::is_control)
                    && key.split_once(':').is_some_and(|(kind, subject)| {
                        ALL_KINDS.contains(&kind) && !subject.is_empty()
                    })
            })
    }

    /// True when `condition` is one the owner asked not to hear about again.
    #[must_use]
    pub fn ignores(&self, condition: &HealthCondition) -> bool {
        let key = condition.key();
        self.ignore.iter().any(|ignored| {
            *ignored == key || Self::is_project_wide_stalled_issue_key(ignored, condition)
        })
    }

    /// #7455: `stalled_issue:<project id>` covers every stalled Issue of that
    /// project (subject `<project id>:<display number>`), for a project held
    /// idle by a pause that has no typed field.
    fn is_project_wide_stalled_issue_key(ignored: &str, condition: &HealthCondition) -> bool {
        condition.kind == KIND_STALLED_ISSUE
            && ignored
                .strip_prefix(KIND_STALLED_ISSUE)
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some_and(|project| {
                    condition
                        .subject
                        .split_once(':')
                        .is_some_and(|(owner, _)| owner == project)
                })
    }
}

/// Whether `value` is an accepted `health_disk_used_pct`: 0 (off) or in range.
#[must_use]
pub const fn is_valid_disk_used_pct(value: u64) -> bool {
    value == 0
        || (value >= HEALTH_DISK_USED_PCT_MIN as u64 && value <= HEALTH_DISK_USED_PCT_MAX as u64)
}

/// Whether `value` is an accepted `health_thermal_c`: 0 (off) or in range.
#[must_use]
pub const fn is_valid_thermal_c(value: u64) -> bool {
    value == 0 || (value >= HEALTH_THERMAL_C_MIN as u64 && value <= HEALTH_THERMAL_C_MAX as u64)
}

/// Whether the QA lag threshold is off or in the supported range.
#[must_use]
pub const fn is_valid_qa_lag_hours(value: u64) -> bool {
    value <= HEALTH_QA_LAG_HOURS_MAX as u64
}

#[must_use]
pub const fn is_valid_no_increment_handoffs(value: u64) -> bool {
    value == 0
        || (value >= HEALTH_NO_INCREMENT_HANDOFFS_MIN as u64
            && value <= HEALTH_NO_INCREMENT_HANDOFFS_MAX as u64)
}

#[must_use]
pub const fn is_valid_no_increment_handoff_kb(value: u64) -> bool {
    value == 0
        || (value >= HEALTH_NO_INCREMENT_HANDOFF_KB_MIN as u64
            && value <= HEALTH_NO_INCREMENT_HANDOFF_KB_MAX as u64)
}

/// Whether `value` is an accepted `health_stuck_minutes`: 0 (off) or in range.
#[must_use]
pub const fn is_valid_stuck_minutes(value: u64) -> bool {
    value == 0
        || (value >= HEALTH_STUCK_MINUTES_MIN as u64 && value <= HEALTH_STUCK_MINUTES_MAX as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_kinds_contains_every_kind_constant_exactly_once() {
        // Read the declarations rather than maintain a second list that could
        // omit the same new constant as ALL_KINDS. KIND_* values are string literals.
        let source = include_str!("health_anomaly.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let mut declared_count = 0;
        for declaration in source
            .split("pub const ")
            .filter(|declaration| declaration.starts_with("KIND_"))
        {
            let (name, definition) = declaration.split_once(':').unwrap();
            let (_, value) = definition.split_once('=').unwrap();
            let literal = value.split_once(';').unwrap().0.trim();
            let kind: String = serde_json::from_str(literal)
                .unwrap_or_else(|error| panic!("{name} must be a string literal: {error}"));
            assert_eq!(
                ALL_KINDS.iter().filter(|entry| **entry == kind).count(),
                1,
                "{name} must appear in ALL_KINDS exactly once"
            );
            declared_count += 1;
        }
        assert!(declared_count > 0);
        assert_eq!(ALL_KINDS.len(), declared_count);
    }

    #[test]
    fn spec_accepts_only_known_kinds_and_bounded_keys() {
        assert!(HealthAnomalySpec::default().is_valid());
        let ok = HealthAnomalySpec {
            ignore: vec![format!("{KIND_HUB_DISK_HIGH}:/")],
            ..HealthAnomalySpec::default()
        };
        assert!(ok.is_valid());
        for bad in [
            "",
            "hub_disk_high",
            "hub_disk_high:",
            "nonsense:/",
            "hub_disk_high:\n",
        ] {
            let spec = HealthAnomalySpec {
                ignore: vec![bad.to_string()],
                ..HealthAnomalySpec::default()
            };
            assert!(!spec.is_valid(), "{bad:?}");
        }
        assert_eq!(HEALTH_MAX_IGNORE, 256);
        let at_cap = HealthAnomalySpec {
            ignore: (0..HEALTH_MAX_IGNORE)
                .map(|n| format!("{KIND_CPU_HOT}:{n}"))
                .collect(),
            ..HealthAnomalySpec::default()
        };
        assert!(at_cap.is_valid());
        let too_long = HealthAnomalySpec {
            ignore: vec![format!(
                "{KIND_CPU_HOT}:{}",
                "a".repeat(HEALTH_MAX_IGNORE_KEY_BYTES)
            )],
            ..HealthAnomalySpec::default()
        };
        assert!(!too_long.is_valid());
        let many = HealthAnomalySpec {
            ignore: (0..=HEALTH_MAX_IGNORE)
                .map(|n| format!("{KIND_CPU_HOT}:{n}"))
                .collect(),
            ..HealthAnomalySpec::default()
        };
        assert!(!many.is_valid());
    }

    #[test]
    fn ignore_matches_the_exact_kind_and_subject() {
        let spec = HealthAnomalySpec {
            ignore: vec![format!("{KIND_HUB_DISK_HIGH}:/")],
            ..HealthAnomalySpec::default()
        };
        assert!(spec.ignores(&HealthCondition::new(KIND_HUB_DISK_HIGH, "/", "98%")));
        assert!(!spec.ignores(&HealthCondition::new(KIND_HUB_DISK_HIGH, "/home", "98%")));
        assert!(!spec.ignores(&HealthCondition::new(KIND_CPU_HOT, "/", "90 C")));
    }

    #[test]
    fn setting_validators_accept_zero_or_the_range() {
        assert!(is_valid_disk_used_pct(0) && is_valid_disk_used_pct(90));
        assert!(!is_valid_disk_used_pct(49) && !is_valid_disk_used_pct(100));
        assert!(is_valid_thermal_c(0) && is_valid_thermal_c(80));
        assert!(!is_valid_thermal_c(59) && !is_valid_thermal_c(111));
        assert!(is_valid_stuck_minutes(0) && is_valid_stuck_minutes(30));
        assert!(!is_valid_stuck_minutes(4) && !is_valid_stuck_minutes(721));
        assert!(is_valid_no_increment_handoffs(0) && is_valid_no_increment_handoffs(3));
        assert!(!is_valid_no_increment_handoffs(1) && !is_valid_no_increment_handoffs(101));
        assert!(is_valid_no_increment_handoff_kb(0) && is_valid_no_increment_handoff_kb(64));
        assert!(!is_valid_no_increment_handoff_kb(7) && !is_valid_no_increment_handoff_kb(4097));
    }

    #[test]
    fn a_condition_line_prints_the_exact_ignore_key_and_a_quoted_detail() {
        let condition = HealthCondition::new(KIND_PM_SEAT_BLOCKED, "abc", "status=Failed");
        assert_eq!(condition.key(), "pm_seat_succession_blocked:abc");
        assert_eq!(
            condition.line(),
            r#"- condition=pm_seat_succession_blocked subject=abc ignore_key=pm_seat_succession_blocked:abc detail="status=Failed""#
        );
    }

    /// Cuts the printed `ignore_key=` field out of a wake line the way a manager does.
    fn printed_key(line: &str) -> String {
        let rest = line
            .split_once(" ignore_key=")
            .expect("an ignore_key field")
            .1;
        let (key, _) = rest.split_once(" detail=").expect("a detail field");
        key.to_string()
    }

    #[test]
    fn the_printed_key_round_trips_into_an_ignore_list() {
        let condition = HealthCondition::new(
            KIND_PROVIDER_AUTH_FAILURE,
            "hub:Codex",
            "auth rejected (401-class) on launch",
        );
        let line = condition.line();
        assert_eq!(
            line,
            r#"- condition=provider_auth_failure subject=hub:Codex ignore_key=provider_auth_failure:hub:Codex detail="auth rejected (401-class) on launch""#
        );
        let spec = HealthAnomalySpec {
            ignore: vec![printed_key(&line)],
            ..HealthAnomalySpec::default()
        };
        assert!(spec.is_valid());
        assert!(spec.ignores(&condition));
        let other = HealthCondition::new(KIND_PROVIDER_AUTH_FAILURE, "hub:Claude", "x");
        assert!(!spec.ignores(&other));
    }

    #[test]
    fn a_detail_with_quotes_or_newlines_cannot_forge_a_second_field() {
        let condition = HealthCondition::new(KIND_CPU_HOT, "hub", "a\"\n- ignore_key=cpu_hot:x");
        let line = condition.line();
        assert!(!line.contains('\n'), "{line}");
        assert_eq!(printed_key(&line), "cpu_hot:hub");
    }
}
