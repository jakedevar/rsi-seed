// Frozen fixture (#6134): crates/rsi-common/src/sandbox_storage.rs verbatim at
// deployed 5e6ac480550813022be985d56326d44e328726b9, without its tests, followed
// by this fixture's own test of a new daemon's default reply. It is the
// decoder (serde shape plus validate_wire) a deployed TUI applies to
// GetSandboxStorageStatus and RunSandboxBuildCacheReclaim replies. Never edit
// it to follow the live contract: a test that stops decoding here is a
// cross-version break.
#![allow(dead_code, clippy::all, clippy::pedantic)]

//! Strict shared wire contract for sandbox target-cache maintenance.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Historical report shape emitted before durable sweep state existed.
pub const SANDBOX_BUILD_CACHE_REPORT_VERSION: u8 = 1;
pub const SANDBOX_BUILD_CACHE_REPORT_VERSION_V2: u8 = 2;
pub const SANDBOX_BUILD_CACHE_RECLAIM_TTL_SECS_MIN: u64 = 1;
pub const SANDBOX_BUILD_CACHE_RECLAIM_TTL_SECS_MAX: u64 = 30 * 24 * 60 * 60;
pub const SANDBOX_BUILD_CACHE_RECLAIM_INTERVAL_SECS_MIN: u64 = 60;
pub const SANDBOX_BUILD_CACHE_RECLAIM_INTERVAL_SECS_MAX: u64 = 24 * 60 * 60;
pub const SANDBOX_BUILD_CACHE_RECLAIM_HIGH_WATERMARK_PCT_MIN: u8 = 2;
pub const SANDBOX_BUILD_CACHE_RECLAIM_HIGH_WATERMARK_PCT_MAX: u8 = 99;
pub const SANDBOX_BUILD_CACHE_RECLAIM_LOW_WATERMARK_PCT_MIN: u8 = 1;
pub const SANDBOX_BUILD_CACHE_RECLAIM_LOW_WATERMARK_PCT_MAX: u8 = 98;
pub const SANDBOX_BUILD_CACHE_RECLAIM_MAX_CANDIDATES_MIN: u32 = 1;
pub const SANDBOX_BUILD_CACHE_RECLAIM_MAX_CANDIDATES_MAX: u32 = 1024;
/// Refusal samples one pass reports, and how many of them one skip reason may
/// hold, so a single noisy reason cannot hide the others (#1575).
pub const SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_MAX: usize = 24;
pub const SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_PER_REASON: usize = 4;
/// Live-consumer refusals are all named, outside the two bounds above (#3364):
/// the operator needs to see which consumer pins each target, not a sample of
/// four. This is the separate, larger bound on that one reason.
pub const SANDBOX_BUILD_CACHE_LIVE_CONSUMER_SAMPLES_MAX: usize = 256;
/// Longest subject (a top-level `target/` entry name, a process id) a refusal
/// check carries; longer names are cut, never rejected.
pub const SANDBOX_RECLAIM_CHECK_SUBJECT_MAX: usize = 40;
const SANDBOX_RECLAIM_CHECK_TOKEN_MAX: usize = 96;
/// Top-level `target/` directory the TUI e2e harness preserves its run
/// artifacts in. The harness writes it and build-cache reclaim recognises it
/// from this one name (#1838), so a worker that ran the e2e suite stays
/// reclaimable. Add any further harness-owned `target/` directory here, not as
/// a second literal in the reclaim allowlist.
pub const E2E_ARTIFACTS_DIR_NAME: &str = "e2e-artifacts";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxBuildCacheReclaimConfig {
    pub enabled: bool,
    pub ttl_secs: u64,
    pub interval_secs: u64,
    pub high_watermark_pct: u8,
    pub low_watermark_pct: u8,
    pub max_candidates: u32,
}

impl SandboxBuildCacheReclaimConfig {
    pub fn validate(self) -> Result<Self, &'static str> {
        if !(SANDBOX_BUILD_CACHE_RECLAIM_TTL_SECS_MIN..=SANDBOX_BUILD_CACHE_RECLAIM_TTL_SECS_MAX)
            .contains(&self.ttl_secs)
        {
            return Err("target-cache TTL is outside 1..=2592000 seconds");
        }
        if !(SANDBOX_BUILD_CACHE_RECLAIM_INTERVAL_SECS_MIN
            ..=SANDBOX_BUILD_CACHE_RECLAIM_INTERVAL_SECS_MAX)
            .contains(&self.interval_secs)
        {
            return Err("target-cache interval is outside 60..=86400 seconds");
        }
        if !(SANDBOX_BUILD_CACHE_RECLAIM_HIGH_WATERMARK_PCT_MIN
            ..=SANDBOX_BUILD_CACHE_RECLAIM_HIGH_WATERMARK_PCT_MAX)
            .contains(&self.high_watermark_pct)
        {
            return Err("target-cache high watermark is outside 2..=99");
        }
        if !(SANDBOX_BUILD_CACHE_RECLAIM_LOW_WATERMARK_PCT_MIN
            ..=SANDBOX_BUILD_CACHE_RECLAIM_LOW_WATERMARK_PCT_MAX)
            .contains(&self.low_watermark_pct)
        {
            return Err("target-cache low watermark is outside 1..=98");
        }
        if self.low_watermark_pct >= self.high_watermark_pct {
            return Err("low watermark must be less than high watermark");
        }
        if !(SANDBOX_BUILD_CACHE_RECLAIM_MAX_CANDIDATES_MIN
            ..=SANDBOX_BUILD_CACHE_RECLAIM_MAX_CANDIDATES_MAX)
            .contains(&self.max_candidates)
        {
            return Err("target-cache candidate budget is outside 1..=1024");
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxFilesystemStats {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
    pub used_percent: u8,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBuildCacheReclaimSkipReason {
    FreshOrInvalidTimestamp,
    ActiveOwner,
    ActiveMapBusy,
    StoreBusy,
    RootBusy,
    CustodyOrGenerationDrift,
    GitOrRootIdentityRefusal,
    TargetAbsent,
    TargetNotDirectory,
    TargetSymlink,
    MountOrDeviceCrossing,
    TargetIdentityChanged,
    StageConflict,
    InvalidRecoveryEntry,
    RejectedRecoveryEntry,
    Openat2Unavailable,
    UnreadableEntry,
    StagedDeletionIncomplete,
    RecoveryEntryBudget,
    FilesystemEntryBudget,
    ByteBudget,
    DurationBudget,
    DepthBudget,
    /// An enabled wake, pending restart intent, manager seat or running job
    /// still needs the owner's `target/` (#1564).
    LiveConsumer,
    /// `target/` holds a top-level entry that is neither Cargo output nor RSI
    /// scratch; it may be someone's state, so the whole tree is retained.
    TargetUnrecognizedContent,
}

impl SandboxBuildCacheReclaimSkipReason {
    /// Every variant, in declaration order.
    pub const ALL: [Self; 25] = [
        Self::FreshOrInvalidTimestamp,
        Self::ActiveOwner,
        Self::ActiveMapBusy,
        Self::StoreBusy,
        Self::RootBusy,
        Self::CustodyOrGenerationDrift,
        Self::GitOrRootIdentityRefusal,
        Self::TargetAbsent,
        Self::TargetNotDirectory,
        Self::TargetSymlink,
        Self::MountOrDeviceCrossing,
        Self::TargetIdentityChanged,
        Self::StageConflict,
        Self::InvalidRecoveryEntry,
        Self::RejectedRecoveryEntry,
        Self::Openat2Unavailable,
        Self::UnreadableEntry,
        Self::StagedDeletionIncomplete,
        Self::RecoveryEntryBudget,
        Self::FilesystemEntryBudget,
        Self::ByteBudget,
        Self::DurationBudget,
        Self::DepthBudget,
        Self::LiveConsumer,
        Self::TargetUnrecognizedContent,
    ];

    /// The serde spelling, for reports and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FreshOrInvalidTimestamp => "fresh_or_invalid_timestamp",
            Self::ActiveOwner => "active_owner",
            Self::ActiveMapBusy => "active_map_busy",
            Self::StoreBusy => "store_busy",
            Self::RootBusy => "root_busy",
            Self::CustodyOrGenerationDrift => "custody_or_generation_drift",
            Self::GitOrRootIdentityRefusal => "git_or_root_identity_refusal",
            Self::TargetAbsent => "target_absent",
            Self::TargetNotDirectory => "target_not_directory",
            Self::TargetSymlink => "target_symlink",
            Self::MountOrDeviceCrossing => "mount_or_device_crossing",
            Self::TargetIdentityChanged => "target_identity_changed",
            Self::StageConflict => "stage_conflict",
            Self::InvalidRecoveryEntry => "invalid_recovery_entry",
            Self::RejectedRecoveryEntry => "rejected_recovery_entry",
            Self::Openat2Unavailable => "openat2_unavailable",
            Self::UnreadableEntry => "unreadable_entry",
            Self::StagedDeletionIncomplete => "staged_deletion_incomplete",
            Self::RecoveryEntryBudget => "recovery_entry_budget",
            Self::FilesystemEntryBudget => "filesystem_entry_budget",
            Self::ByteBudget => "byte_budget",
            Self::DurationBudget => "duration_budget",
            Self::DepthBudget => "depth_budget",
            Self::LiveConsumer => "live_consumer",
            Self::TargetUnrecognizedContent => "target_unrecognized_content",
        }
    }

    /// True for a per-pass budget (bytes, wall time, filesystem or recovery
    /// entries) that resets at the next pass. A staged reclaim that stops on
    /// one is resumed by the next pass's intent sweep, so it is not friction
    /// (#222). `DepthBudget` is not here: it is a property of the tree, and a
    /// later pass meets the same depth.
    pub const fn resumes_next_pass(self) -> bool {
        matches!(
            self,
            Self::ByteBudget
                | Self::DurationBudget
                | Self::FilesystemEntryBudget
                | Self::RecoveryEntryBudget
        )
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBuildCacheReclaimStopReason {
    Disabled,
    NoCandidates,
    Completed,
    LowWatermark,
    CandidateBudget,
    AllRefused,
    RecoveryOnly,
    RecoveryEntryBudget,
    FilesystemEntryBudget,
    ByteBudget,
    DurationBudget,
    DepthBudget,
}

/// The exact check that refused one reclaim candidate: a stable snake_case
/// name, optionally with a short subject (the offending top-level `target/`
/// entry, a process id). `Copy` so it rides in the store's reclaim outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SandboxReclaimCheck {
    name: &'static str,
    subject: [u8; SANDBOX_RECLAIM_CHECK_SUBJECT_MAX],
    subject_len: u8,
}

impl SandboxReclaimCheck {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            subject: [0; SANDBOX_RECLAIM_CHECK_SUBJECT_MAX],
            subject_len: 0,
        }
    }

    /// Attach a subject. Bytes outside printable ASCII (and the `:` separator)
    /// become `?`, so an arbitrary file name is safe to log and report.
    pub fn with_subject(name: &'static str, subject: impl AsRef<[u8]>) -> Self {
        let mut check = Self::new(name);
        for byte in subject
            .as_ref()
            .iter()
            .take(SANDBOX_RECLAIM_CHECK_SUBJECT_MAX)
        {
            check.subject[usize::from(check.subject_len)] =
                if byte.is_ascii_graphic() && *byte != b':' {
                    *byte
                } else {
                    b'?'
                };
            check.subject_len += 1;
        }
        check
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn subject(&self) -> Option<&str> {
        (self.subject_len > 0)
            .then(|| std::str::from_utf8(&self.subject[..usize::from(self.subject_len)]).ok())
            .flatten()
    }

    /// `name` or `name:subject`: the wire spelling.
    pub fn token(&self) -> String {
        match self.subject() {
            Some(subject) => format!("{}:{subject}", self.name),
            None => self.name.to_string(),
        }
    }
}

/// One refused candidate, named. Reports keep a bounded sample (see
/// [`SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_MAX`]) so a manager can see which
/// sandbox failed which check without reading daemon logs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxBuildCacheReclaimRefusalV2 {
    pub session_id: Uuid,
    pub custody_id: Uuid,
    pub reason: SandboxBuildCacheReclaimSkipReason,
    pub check: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxBuildCacheReclaimReport {
    pub version: u8,
    pub dry_run: bool,
    pub enabled: bool,
    pub config: SandboxBuildCacheReclaimConfig,
    pub pressure_active_before: bool,
    pub pressure_active_after: bool,
    pub filesystem_before: SandboxFilesystemStats,
    pub filesystem_after: SandboxFilesystemStats,
    pub candidates_considered: u32,
    pub eligible_candidates: u32,
    pub skip_counts: BTreeMap<SandboxBuildCacheReclaimSkipReason, u32>,
    /// Definite future capacity claim. The daemon conservatively emits zero:
    /// external hard links cannot be frozen between preview and deletion.
    pub would_reclaim_count: u32,
    /// Definite future capacity bytes, not a point-in-time footprint estimate.
    /// Exact capacity is available only in `reclaimed_bytes` after deletion.
    pub would_reclaim_bytes: u64,
    pub staged_count: u32,
    pub staged_bytes: u64,
    pub newly_staged_count: u32,
    pub newly_staged_bytes: u64,
    pub recovered_count: u32,
    pub recovered_bytes: u64,
    pub pending_count: u32,
    pub pending_bytes: u64,
    pub fully_removed_count: u32,
    pub reclaimed_bytes: u64,
    pub stopped_at_low_watermark: bool,
    pub candidate_budget_exhausted: bool,
    pub stop_reason: SandboxBuildCacheReclaimStopReason,
}

impl SandboxBuildCacheReclaimReport {
    pub fn validate_wire(self) -> Result<Self, &'static str> {
        if self.version != SANDBOX_BUILD_CACHE_REPORT_VERSION {
            return Err("unsupported sandbox target-cache report version");
        }
        self.config.validate()?;
        if self.enabled != self.config.enabled {
            return Err("sandbox target-cache report/config enabled mismatch");
        }
        Ok(self)
    }
}

/// One ordered terminal-candidate key. Store preserves historical RFC3339
/// spellings verbatim because this value is a key into the existing relation;
/// the UUID breaks equal-string ties.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxTargetReclaimKeyV2 {
    pub updated_at: String,
    pub session_id: Uuid,
}

/// Durable terminal-candidate sweep evidence attached to a V2 report.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxTargetReclaimSweepV2 {
    pub cycle_before: u64,
    pub cycle_after: u64,
    pub cursor_before: Option<SandboxTargetReclaimKeyV2>,
    pub cursor_after: Option<SandboxTargetReclaimKeyV2>,
    pub upper_bound: Option<SandboxTargetReclaimKeyV2>,
    pub page_key_digest: String,
    pub reserved: bool,
    pub wrapped: bool,
}

/// Recovery-queue continuation evidence. Slice 3 assigns the opaque cursor's
/// bucket representation; callers can observe it but cannot choose entries.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxTargetRecoverySweepV2 {
    pub cycle_before: u64,
    pub cycle_after: u64,
    pub cursor_before: Option<String>,
    pub cursor_after: Option<String>,
    /// Actual passes persist cursor progress. Dry-runs observe the same
    /// bucket without creating or advancing scheduler state.
    pub reserved: bool,
    pub wrapped: bool,
    pub entries_deleted: u64,
    /// Exact count for the entire active recovery queue. Producers must emit
    /// `None` unless every bucket and the legacy flat namespace were observed
    /// completely in the same pass.
    pub residual_entries: Option<u64>,
    pub legacy_migrated: u32,
    pub nonprogress_count: u32,
    /// Independently scheduled registered v3 intents. Historical V2 payloads
    /// predate this field and decode it as absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_sweep: Option<SandboxTargetReclaimIntentSweepV2>,
    /// Active and terminal durable intent inventory at the end of the pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_counts: Option<SandboxTargetReclaimIntentCountsV2>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxTargetReclaimIntentSweepV2 {
    pub cycle_before: u64,
    pub cycle_after: u64,
    pub cursor_before: Option<u64>,
    pub cursor_after: Option<u64>,
    pub upper_bound: Option<u64>,
    pub page_key_digest: String,
    pub reserved: bool,
    pub wrapped: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxTargetReclaimIntentCountsV2 {
    pub prepared: u32,
    pub staged: u32,
    pub deleting: u32,
    pub completed: u32,
    pub abandoned: u32,
    /// Active intents that have not changed state for longer than the stuck
    /// bound (#2731). Absent when none is stuck and on older payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stuck: Option<SandboxTargetReclaimIntentStuckV1>,
}

/// Residual (`Prepared`/`Staged`/`Deleting`) reclaim intents older than
/// `older_than_secs` since their last state change, with the reason they are
/// reported rather than silently retained (#2731).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxTargetReclaimIntentStuckV1 {
    pub prepared: u32,
    pub staged: u32,
    pub deleting: u32,
    pub older_than_secs: u64,
    pub oldest_age_secs: u64,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBuildCacheReclaimPassContentionV2 {
    StoreBusy,
}

/// V2 envelope keeps the complete V1 payload intact while adding durable
/// continuation evidence. This lets stored V1 JSON remain decodable without
/// making new fields optional on newly emitted V2 reports.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxBuildCacheReclaimReportV2 {
    pub version: u8,
    pub report: SandboxBuildCacheReclaimReport,
    pub candidate_sweep: SandboxTargetReclaimSweepV2,
    pub recovery_sweep: SandboxTargetRecoverySweepV2,
    pub pass_contention: Option<SandboxBuildCacheReclaimPassContentionV2>,
    /// A bounded sample of refused candidates and the exact check each failed.
    /// Payloads from before #1575 decode it as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refusals: Vec<SandboxBuildCacheReclaimRefusalV2>,
    /// The hub's shared cargo `debug/` cache, which no sandbox owns (#1607).
    /// Payloads from before #1607 decode it as absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_target: Option<SandboxSharedTargetReclaimV1>,
    /// Sandbox directories no live session owns whose `target/` build output
    /// is on disk (#2682): orphans with no session row and the leftovers of
    /// sessions that ended without a live custody root. Only the `target/`
    /// is ever reclaimed, never the source worktree. Payloads from before
    /// #2682 decode it as absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stray_targets: Option<SandboxStrayTargetsV1>,
    /// The registered manager build targets under `<data dir>/build-targets`
    /// (#3261): bytes held live versus reclaimable, and why each kept one is
    /// kept. Payloads from before #3261 decode it as absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_targets: Option<SandboxBuildTargetsV1>,
    /// The merge queue's compile-probe target and the automatic full-library
    /// QA scratch, which no sandbox owns (#4050): each with its idle age and
    /// the reason it was reclaimed or kept. Payloads from before #4050 decode
    /// it as absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_scratch_targets: Option<SandboxIdleScratchTargetsV1>,
    /// RFC3339 time (nanoseconds) the daemon computed this report. Set on a
    /// status read served from the daemon's preview cache (#2604); absent on
    /// older payloads and on a pass report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computed_at: Option<String>,
    /// Milliseconds between `computed_at` and the moment the daemon served
    /// this report (#2604); 0 for a report computed for this very call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
}

/// What one pass decided about the shared cargo `debug/` directory.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxSharedTargetReclaimOutcome {
    /// No shared target directory resolved, or it has no `debug/`.
    Absent,
    /// `debug/` is a symlink or not a directory; it is never followed.
    Unsafe,
    /// The platform cannot prove the cache has no live consumer.
    Unsupported,
    /// Newest write is younger than the idle floor.
    Fresh,
    /// A cargo build holds `debug/.cargo-lock`.
    LockHeld,
    /// A process still uses the cache (the check names its pid).
    LiveConsumer,
    /// The cache could not be inspected completely; nothing was touched.
    Unreadable,
    /// Idle and unused, but disk pressure is not active (or the pass is
    /// disabled), so the cache is kept.
    PressureInactive,
    /// Dry-run: a pressure pass would reclaim it.
    WouldReclaim,
    /// Removed in full.
    Reclaimed,
    /// Staged out of place; deletion continues on the next pass.
    Partial,
}

/// Shared cargo `debug/` reclaim evidence. `release/` is never considered.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxSharedTargetReclaimV1 {
    pub outcome: SandboxSharedTargetReclaimOutcome,
    /// The exact refusing check (`name` or `name:subject`), when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// Seconds since the newest write seen, when the cache was inspected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    /// Idle floor applied: 30 minutes under pressure (which bypasses the
    /// target-cache TTL, as for sandbox targets), else the TTL.
    pub min_idle_secs: u64,
    /// Allocated bytes seen by a bounded dry-run walk (a lower bound when
    /// `measured_truncated`), or by the removal itself.
    pub measured_bytes: u64,
    pub measured_truncated: bool,
    pub reclaimed_bytes: u64,
    /// An earlier pass's staged deletion is still unfinished.
    pub staged_pending: bool,
}

/// Most build targets one report names; the totals still count the rest.
pub const SANDBOX_BUILD_TARGETS_SAMPLES_MAX: usize = 64;

/// Where a registered build target stands (#3261).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBuildTargetState {
    /// A live consumer holds it (a running job, an installed link or a deploy
    /// root): it is in use and stays.
    Live,
    /// Idle past the age floor with every proof passing: the scratch proof
    /// would delete it.
    Reclaimable,
    /// Kept for the named reason (too young, unpublished git history, ...).
    Kept,
}

/// The precise proof that could not be completed for a retained entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnprovenProof {
    RootOpen,
    RootEnumeration,
    CandidatePin,
    CandidateIdentity,
    FilesystemBoundary,
    LegacyProvenance,
    ConsumerInventory,
    JobInventory,
    CacheContents,
    ResumeManifest,
    LanderOwner,
    AgeWalk,
    BudgetBeforeCensus,
    Census,
    HolderInventory,
    GitProof,
    RecheckPin,
    RecheckFilesystemBoundary,
    RecheckConsumerInventory,
    RecheckLanderOwner,
    RecheckCensus,
    RecheckHolderInventory,
    RecheckGitProof,
    RecheckBudget,
}

/// One registered build target and what the scratch pass decided about it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxBuildTargetV1 {
    /// The allocation's directory name under `build-targets` (never a path).
    pub name: String,
    pub state: SandboxBuildTargetState,
    /// A closed token naming why it stays or why it is reclaimable.
    pub reason: String,
    /// Closed token identifying the failed proof when reason is `not_provable_safe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproven_proof: Option<UnprovenProof>,
    /// Seconds since the newest write below it, when established.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    /// Allocated bytes, when the bounded walk covered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// The worktree the target was allocated for, when it was recorded (#646).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// An open job working in that worktree, when one is known (#646).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

/// The registered build targets one pass saw.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxBuildTargetsV1 {
    /// Targets found, including those past the sample bound.
    pub total_count: u32,
    /// Bytes of targets a live consumer holds (a lower bound).
    pub live_bytes: u64,
    /// Bytes of targets the pass would reclaim.
    pub reclaimable_bytes: u64,
    /// Bytes of targets kept for a reason.
    pub kept_bytes: u64,
    /// Largest first, at most [`SANDBOX_BUILD_TARGETS_SAMPLES_MAX`].
    pub entries: Vec<SandboxBuildTargetV1>,
}

impl SandboxBuildTargetsV1 {
    pub fn validate_wire(&self) -> Result<(), &'static str> {
        if self.entries.len() > SANDBOX_BUILD_TARGETS_SAMPLES_MAX {
            return Err("build-target sample is unbounded");
        }
        for entry in &self.entries {
            if entry.name.is_empty() || entry.name.len() > 255 || entry.name.contains('/') {
                return Err("build-target name is not a directory name");
            }
            if entry.reason.is_empty()
                || entry.reason.len() > SANDBOX_RECLAIM_CHECK_TOKEN_MAX
                || !entry.reason.bytes().all(|byte| byte.is_ascii_graphic())
            {
                return Err("build-target reason is not a bounded token");
            }
            if entry
                .worktree
                .as_deref()
                .is_some_and(|text| text.len() > 4096 || text.chars().any(char::is_control))
            {
                return Err("build-target worktree is not a bounded path");
            }
            if entry.job_id.as_deref().is_some_and(|text| {
                text.is_empty()
                    || text.len() > 64
                    || !text.bytes().all(|byte| byte.is_ascii_graphic())
            }) {
                return Err("build-target job id is not a bounded token");
            }
        }
        Ok(())
    }
}

/// Most stray entries one report carries; the totals still count the rest.
pub const SANDBOX_STRAY_TARGETS_SAMPLES_MAX: usize = 64;
/// Separate bounded diagnostic list; it never changes reclaim authority.
pub const SANDBOX_STRAY_PROCESS_BLOCKERS_MAX: usize = 32;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxStrayProcessRefusal {
    RefusedActiveConsumer,
    RefusedUnprovableResident,
    RefusedUnstableInventory,
    RefusedInventoryUnavailable,
    RefusedBudget,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxStrayProcessProof {
    ActiveConsumer,
    NativeReadFailed,
    /// A parsed empty record from a platform binary cannot establish absence.
    /// This is a policy refusal, never a claimed sysctl EPERM.
    EnvironmentWithheldOrEmpty,
    MalformedEnvironment,
    MalformedNativeRecord,
    IdentityChanged,
    NewPid,
    InventoryUnavailable,
    BudgetExhausted,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxStrayProcessBlockerV1 {
    /// None for a whole-inventory failure.
    pub pid: Option<u32>,
    /// Kernel process name only; never argv, environment or executable path.
    pub name: Option<String>,
    pub name_truncated: bool,
    pub name_errno: Option<i32>,
    pub platform_binary: Option<bool>,
    pub platform_binary_errno: Option<i32>,
    /// Metadata is withheld if the process incarnation cannot be rechecked.
    pub metadata_identity_verified: bool,
    pub proof: SandboxStrayProcessProof,
    pub operation: String,
    /// An observed native errno only; policy refusals leave this null.
    pub errno: Option<i32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxStrayProcessScanV1 {
    pub refusal: SandboxStrayProcessRefusal,
    pub attempts: u32,
    pub elapsed_millis: u64,
    /// False when the collection budget or inventory read prevented visiting
    /// all processes. True does not mean complete consumer proof succeeded.
    pub collection_complete: bool,
    /// Number of blocker records seen, including records beyond the bound.
    pub blocker_count: u32,
    pub blockers_truncated: bool,
    pub blockers: Vec<SandboxStrayProcessBlockerV1>,
}

/// Why a sandbox directory's `target/` has no live owner (#2682).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxStrayTargetKind {
    /// No session row and no custody root names the directory.
    Orphan,
    /// Only finished sessions without a live custody root name it (a failed
    /// or quarantined cleanup, or a purged row whose directory survived).
    Detached,
}

/// One stray sandbox `target/` directory and what the pass decided about it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxStrayTargetV1 {
    /// The sandbox directory's name under the sandbox base (never a path).
    pub name: String,
    pub kind: SandboxStrayTargetKind,
    /// The finished session that last named the directory, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub outcome: SandboxSharedTargetReclaimOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// Additive audit detail; absent in older reports and on other platforms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_scan: Option<SandboxStrayProcessScanV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    pub measured_bytes: u64,
    pub measured_truncated: bool,
    pub reclaimed_bytes: u64,
    pub staged_pending: bool,
}

/// All stray targets one pass saw. Pressure alone makes them reclaimable.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxStrayTargetsV1 {
    /// Strays found, including those past the sample bound.
    pub total_count: u32,
    /// Allocated bytes seen across the sampled entries (a lower bound).
    pub total_measured_bytes: u64,
    /// Bytes freed this pass.
    pub reclaimed_bytes: u64,
    /// Largest first, at most [`SANDBOX_STRAY_TARGETS_SAMPLES_MAX`].
    pub entries: Vec<SandboxStrayTargetV1>,
}

impl SandboxStrayTargetsV1 {
    pub fn validate_wire(&self) -> Result<(), &'static str> {
        if self.entries.len() > SANDBOX_STRAY_TARGETS_SAMPLES_MAX {
            return Err("stray-target sample is unbounded");
        }
        for entry in &self.entries {
            if entry.name.is_empty() || entry.name.len() > 255 || entry.name.contains('/') {
                return Err("stray-target name is not a directory name");
            }
            if let Some(check) = &entry.check {
                if check.is_empty()
                    || check.len() > SANDBOX_RECLAIM_CHECK_TOKEN_MAX
                    || !check.bytes().all(|byte| byte.is_ascii_graphic())
                {
                    return Err("stray-target check is not a bounded token");
                }
            }
            if let Some(scan) = &entry.process_scan {
                if scan.blockers.len() > SANDBOX_STRAY_PROCESS_BLOCKERS_MAX
                    || scan.blocker_count < scan.blockers.len() as u32
                    || scan.blockers_truncated != (scan.blocker_count > scan.blockers.len() as u32)
                    || scan.attempts != 1
                {
                    return Err("stray-process report has invalid bounds");
                }
                for blocker in &scan.blockers {
                    if blocker.name.as_deref().is_some_and(|name| {
                        name.is_empty()
                            || name.len() > 32
                            || !name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    }) || blocker.operation.is_empty()
                        || blocker.operation.len() > 32
                        || !blocker
                            .operation
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b == b'_')
                    {
                        return Err("stray-process metadata is not bounded");
                    }
                }
            }
        }
        Ok(())
    }
}

/// Which persistent scratch target outside every sandbox an idle-scratch entry
/// names (#4050).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxIdleScratchKind {
    /// The merge queue's compile-probe cargo target
    /// (`<data dir>/queue/compile-probe/target`).
    CompileProbe,
    /// The automatic full-library QA scratch under `<data dir>/build-targets`
    /// (the allocation carrying `.rsi-qa-trim-stamp`).
    LibraryQa,
}

/// One persistent scratch target and what the pass decided about it (#4050).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxIdleScratchTargetV1 {
    pub kind: SandboxIdleScratchKind,
    /// The directory's name (`compile-probe`, or the build-target allocation).
    pub name: String,
    pub outcome: SandboxSharedTargetReclaimOutcome,
    /// A closed token naming why the target was reclaimed, is reclaimable or
    /// was kept (`idle_past_floor`, `idle_below_floor`, `compile_probe_running`,
    /// `cargo_lock_held:<lock>`, `process_uses_target:<pid>`, ...).
    pub reason: String,
    /// Seconds since the newest write seen below it, when it was inspected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    /// The idle floor applied.
    pub min_idle_secs: u64,
    pub measured_bytes: u64,
    pub measured_truncated: bool,
    pub reclaimed_bytes: u64,
}

/// The persistent scratch targets one pass saw (#4050).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxIdleScratchTargetsV1 {
    /// Bytes freed this pass.
    pub reclaimed_bytes: u64,
    pub entries: Vec<SandboxIdleScratchTargetV1>,
}

impl SandboxIdleScratchTargetsV1 {
    pub fn validate_wire(&self) -> Result<(), &'static str> {
        if self.entries.len() > 8 {
            return Err("idle-scratch sample is unbounded");
        }
        for entry in &self.entries {
            if entry.name.is_empty() || entry.name.len() > 255 || entry.name.contains('/') {
                return Err("idle-scratch name is not a directory name");
            }
            if entry.reason.is_empty()
                || entry.reason.len() > SANDBOX_RECLAIM_CHECK_TOKEN_MAX
                || !entry.reason.bytes().all(|byte| byte.is_ascii_graphic())
            {
                return Err("idle-scratch reason is not a bounded token");
            }
        }
        Ok(())
    }
}
impl SandboxSharedTargetReclaimV1 {
    pub fn validate_wire(&self) -> Result<(), &'static str> {
        if let Some(check) = &self.check {
            if check.is_empty()
                || check.len() > SANDBOX_RECLAIM_CHECK_TOKEN_MAX
                || !check.bytes().all(|byte| byte.is_ascii_graphic())
            {
                return Err("shared-target reclaim check is not a bounded token");
            }
        }
        Ok(())
    }
}

impl SandboxBuildCacheReclaimReportV2 {
    pub fn validate_wire(self) -> Result<Self, &'static str> {
        if self.version != SANDBOX_BUILD_CACHE_REPORT_VERSION_V2 {
            return Err("unsupported sandbox target-cache V2 report version");
        }
        self.report.clone().validate_wire()?;
        validate_candidate_sweep(&self.candidate_sweep)?;
        validate_recovery_sweep(&self.recovery_sweep)?;
        validate_refusals(&self.refusals)?;
        if let Some(shared) = &self.shared_target {
            shared.validate_wire()?;
        }
        if let Some(strays) = &self.stray_targets {
            strays.validate_wire()?;
        }
        if let Some(targets) = &self.build_targets {
            targets.validate_wire()?;
        }
        if let Some(idle) = &self.idle_scratch_targets {
            idle.validate_wire()?;
        }
        Ok(self)
    }
}

/// Whether a report's refusal list has no room left for another sample of
/// `reason`: the shared sample bound and per-reason bound for every reason but
/// a live consumer, which is named in full under its own bound (#3364). The
/// daemon's collector and [`validate_refusals`] agree through this one rule.
pub fn sandbox_refusal_samples_full(
    refusals: &[SandboxBuildCacheReclaimRefusalV2],
    reason: SandboxBuildCacheReclaimSkipReason,
) -> bool {
    let live = refusals
        .iter()
        .filter(|sample| sample.reason == SandboxBuildCacheReclaimSkipReason::LiveConsumer)
        .count();
    if reason == SandboxBuildCacheReclaimSkipReason::LiveConsumer {
        return live >= SANDBOX_BUILD_CACHE_LIVE_CONSUMER_SAMPLES_MAX;
    }
    let for_reason = refusals
        .iter()
        .filter(|sample| sample.reason == reason)
        .count();
    refusals.len() - live >= SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_MAX
        || for_reason >= SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_PER_REASON
}

fn validate_refusals(refusals: &[SandboxBuildCacheReclaimRefusalV2]) -> Result<(), &'static str> {
    let live = refusals
        .iter()
        .filter(|refusal| refusal.reason == SandboxBuildCacheReclaimSkipReason::LiveConsumer)
        .count();
    if live > SANDBOX_BUILD_CACHE_LIVE_CONSUMER_SAMPLES_MAX {
        return Err("sandbox target-cache live-consumer refusal list is unbounded");
    }
    if refusals.len() - live > SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_MAX {
        return Err("sandbox target-cache refusal sample is unbounded");
    }
    let mut per_reason: BTreeMap<SandboxBuildCacheReclaimSkipReason, usize> = BTreeMap::new();
    for refusal in refusals {
        if refusal.check.is_empty()
            || refusal.check.len() > SANDBOX_RECLAIM_CHECK_TOKEN_MAX
            || !refusal.check.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err("sandbox target-cache refusal check is not a bounded token");
        }
        if refusal.reason == SandboxBuildCacheReclaimSkipReason::LiveConsumer {
            continue;
        }
        let count = per_reason.entry(refusal.reason).or_insert(0);
        *count += 1;
        if *count > SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_PER_REASON {
            return Err("sandbox target-cache refusal sample exceeds its per-reason bound");
        }
    }
    Ok(())
}

/// Backward-compatible decoder for persisted/report-stream JSON.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum SandboxBuildCacheReclaimReportWire {
    V2(SandboxBuildCacheReclaimReportV2),
    V1(SandboxBuildCacheReclaimReport),
}

impl SandboxBuildCacheReclaimReportWire {
    pub fn validate_wire(self) -> Result<Self, &'static str> {
        match self {
            Self::V1(report) => report.validate_wire().map(Self::V1),
            Self::V2(report) => report.validate_wire().map(Self::V2),
        }
    }

    pub fn report(&self) -> &SandboxBuildCacheReclaimReport {
        match self {
            Self::V1(report) => report,
            Self::V2(report) => &report.report,
        }
    }

    pub fn v2(&self) -> Option<&SandboxBuildCacheReclaimReportV2> {
        match self {
            Self::V1(_) => None,
            Self::V2(report) => Some(report),
        }
    }
}

fn validate_candidate_sweep(value: &SandboxTargetReclaimSweepV2) -> Result<(), &'static str> {
    if value.cycle_after < value.cycle_before
        || value.cycle_after > value.cycle_before.saturating_add(1)
    {
        return Err("sandbox target-cache candidate cycle is not forward-only");
    }
    if !is_canonical_sha256(&value.page_key_digest) {
        return Err("sandbox target-cache page-key digest is not canonical");
    }
    if !value.reserved
        && (value.cycle_after != value.cycle_before
            || value.cursor_after != value.cursor_before
            || value.wrapped)
    {
        return Err("unreserved sandbox target-cache evidence claims durable progress");
    }
    if value.wrapped && value.cursor_after.is_some() {
        return Err("wrapped sandbox target-cache evidence retains a cursor");
    }
    if value.cycle_after > value.cycle_before && value.cursor_before.is_some() {
        return Err("new sandbox target-cache cycle starts after a prior cursor");
    }
    if (value.cursor_before.is_some() || value.cursor_after.is_some())
        && value.upper_bound.is_none()
    {
        return Err("sandbox target-cache cursor is missing its upper bound");
    }
    for key in [
        value.cursor_before.as_ref(),
        value.cursor_after.as_ref(),
        value.upper_bound.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if !is_rfc3339_timestamp(&key.updated_at) {
            return Err("sandbox target-cache cursor timestamp is invalid");
        }
    }
    if let (Some(after), Some(upper)) = (&value.cursor_after, &value.upper_bound)
        && (after.updated_at.as_str(), after.session_id)
            > (upper.updated_at.as_str(), upper.session_id)
    {
        return Err("sandbox target-cache cursor exceeds its upper bound");
    }
    if let (Some(before), Some(upper)) = (&value.cursor_before, &value.upper_bound)
        && (before.updated_at.as_str(), before.session_id)
            > (upper.updated_at.as_str(), upper.session_id)
    {
        return Err("sandbox target-cache prior cursor exceeds its upper bound");
    }
    if value.cycle_after == value.cycle_before
        && !value.wrapped
        && let Some(before) = &value.cursor_before
        && value.cursor_after.as_ref().is_none_or(|after| {
            (after.updated_at.as_str(), after.session_id)
                < (before.updated_at.as_str(), before.session_id)
        })
    {
        return Err("sandbox target-cache cursor moves backward");
    }
    Ok(())
}

fn validate_recovery_sweep(value: &SandboxTargetRecoverySweepV2) -> Result<(), &'static str> {
    if value.cycle_after < value.cycle_before
        || value.cycle_after > value.cycle_before.saturating_add(1)
    {
        return Err("sandbox target-cache recovery cycle is not forward-only");
    }
    let parse_bucket = |cursor: &str| {
        (cursor.len() == 2 && cursor.is_ascii())
            .then(|| u8::from_str_radix(cursor, 16).ok())
            .flatten()
    };
    if [
        value.cursor_before.as_deref(),
        value.cursor_after.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|cursor| parse_bucket(cursor).is_none())
    {
        return Err("sandbox target-cache recovery cursor is invalid");
    }
    if !value.reserved
        && (value.cycle_after != value.cycle_before || value.wrapped || value.entries_deleted != 0)
    {
        return Err("unreserved sandbox target-cache recovery evidence claims progress");
    }
    if !value.reserved
        && value.cursor_after != value.cursor_before
        && !(value.cursor_before.is_some() && value.cursor_after.is_none())
    {
        return Err("unreserved sandbox target-cache recovery cursor is inconsistent");
    }
    if value.wrapped && value.cycle_after != value.cycle_before.saturating_add(1) {
        return Err("wrapped sandbox target-cache recovery evidence does not advance cycle");
    }
    if !value.wrapped && value.cycle_after != value.cycle_before {
        return Err("sandbox target-cache recovery cycle advances without wrapping");
    }
    if value.reserved && (value.cursor_before.is_none() || value.cursor_after.is_none()) {
        return Err("reserved sandbox target-cache recovery evidence lacks a bucket cursor");
    }
    if value.reserved {
        let before = parse_bucket(value.cursor_before.as_deref().unwrap()).unwrap();
        let after = parse_bucket(value.cursor_after.as_deref().unwrap()).unwrap();
        if after != before.wrapping_add(1) {
            return Err("sandbox target-cache recovery cursor does not advance one bucket");
        }
    }
    if value.residual_entries == Some(0) && value.nonprogress_count != 0 {
        return Err("sandbox target-cache recovery reports nonprogress without residual work");
    }
    if let Some(intent) = &value.intent_sweep {
        validate_intent_sweep(intent)?;
    }
    Ok(())
}

fn validate_intent_sweep(value: &SandboxTargetReclaimIntentSweepV2) -> Result<(), &'static str> {
    if value.cycle_after < value.cycle_before
        || value.cycle_after > value.cycle_before.saturating_add(1)
    {
        return Err("sandbox target-cache intent cycle is not forward-only");
    }
    if !is_canonical_sha256(&value.page_key_digest) {
        return Err("sandbox target-cache intent page-key digest is not canonical");
    }
    if !value.reserved
        && (value.cycle_after != value.cycle_before
            || value.cursor_after != value.cursor_before
            || value.wrapped)
    {
        return Err("unreserved sandbox target-cache intent evidence claims durable progress");
    }
    if value.wrapped && value.cursor_after.is_some() {
        return Err("wrapped sandbox target-cache intent evidence retains a cursor");
    }
    if value.cycle_after > value.cycle_before && value.cursor_before.is_some() {
        return Err("new sandbox target-cache intent cycle starts after a prior cursor");
    }
    if (value.cursor_before.is_some() || value.cursor_after.is_some())
        && value.upper_bound.is_none()
    {
        return Err("sandbox target-cache intent cursor is missing its upper bound");
    }
    if let Some(upper) = value.upper_bound {
        if value.cursor_before.is_some_and(|cursor| cursor > upper)
            || value.cursor_after.is_some_and(|cursor| cursor > upper)
        {
            return Err("sandbox target-cache intent cursor exceeds its upper bound");
        }
    }
    if value.cycle_after == value.cycle_before
        && !value.wrapped
        && value
            .cursor_before
            .is_some_and(|before| value.cursor_after.is_none_or(|after| after < before))
    {
        return Err("sandbox target-cache intent cursor moves backward");
    }
    Ok(())
}

fn is_canonical_sha256(value: &str) -> bool {
    value.len() == 71
        && value.strip_prefix("sha256:").is_some_and(|hex| {
            hex.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

fn is_rfc3339_timestamp(value: &str) -> bool {
    (20..=40).contains(&value.len()) && chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

// ---- end of the verbatim 5e6ac480 source; the tests below are not part of it.

#[cfg(test)]
mod tests {
    use super::super::tests::{deployed_decode, rich_report};
    use super::{SandboxBuildCacheReclaimReportWire, UnprovenProof};

    /// #6134: a new daemon's default reply (a request without
    /// `include_proof_detail`) decodes with the frozen 5e6ac480 decoder, and a
    /// final job-inventory failure arrives as the token 5e6ac480 emitted.
    #[test]
    fn default_reply_decodes_with_the_deployed_5e6ac480_reader() {
        let rich = serde_json::to_value(rich_report()).unwrap();
        // Why the projection exists: the deployed reader refuses the new fields.
        assert!(deployed_decode(rich).is_err());

        let reply = serde_json::to_value(rich_report().for_reader(false)).unwrap();
        let decoded = deployed_decode(reply).unwrap();
        let SandboxBuildCacheReclaimReportWire::V2(v2) = decoded else {
            panic!("the default reply decoded as V1");
        };
        let targets = v2.build_targets.unwrap();
        assert_eq!(targets.kept_bytes, 22 << 30);
        assert_eq!(
            targets
                .entries
                .iter()
                .map(|entry| (
                    entry.name.as_str(),
                    entry.reason.as_str(),
                    entry.unproven_proof
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    "rsi-build-0001",
                    "not_provable_safe",
                    Some(UnprovenProof::FilesystemBoundary)
                ),
                (
                    "rsi-build-0002",
                    "not_provable_safe",
                    Some(UnprovenProof::JobInventory)
                ),
            ]
        );
        assert_eq!(targets.entries[0].bytes, Some(11 << 30));
        assert_eq!(
            targets.entries[0].worktree.as_deref(),
            Some("/Users/op/.rsi/sandboxes/a")
        );
    }
}
