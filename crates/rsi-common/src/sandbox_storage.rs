//! Shared wire contract for sandbox target-cache maintenance.
//!
//! Readers are tolerant (#6134, "Storage report versioning" in
//! `docs/agents/rsid-rpc-contracts.md`): every report type ignores fields it
//! does not know, and every report enum decodes a token it does not know as
//! `Unknown`, which no daemon emits. The `validate_wire` methods keep every
//! bound, so tolerance never admits an unbounded or malformed value. An older
//! reader of a strict build cannot be fixed this way: a field or token such a
//! reader refuses stays behind a request opt-in
//! ([`SandboxBuildCacheReclaimReportWire::for_reader`]).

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
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
}

impl SandboxBuildCacheReclaimSkipReason {
    /// Every variant a daemon emits, in declaration order (not `Unknown`).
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
            Self::Unknown => "unknown",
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
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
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
pub struct SandboxBuildCacheReclaimRefusalV2 {
    pub session_id: Uuid,
    pub custody_id: Uuid,
    pub reason: SandboxBuildCacheReclaimSkipReason,
    pub check: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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
    /// Reasons a newer daemon added decode as `Unknown`, their counts summed
    /// (#6134).
    #[serde(deserialize_with = "deserialize_skip_counts")]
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
pub struct SandboxTargetReclaimKeyV2 {
    pub updated_at: String,
    pub session_id: Uuid,
}

/// Durable terminal-candidate sweep evidence attached to a V2 report.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
}

/// V2 envelope keeps the complete V1 payload intact while adding durable
/// continuation evidence. This lets stored V1 JSON remain decodable without
/// making new fields optional on newly emitted V2 reports.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
}

/// Shared cargo `debug/` reclaim evidence. `release/` is never considered.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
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
    /// The final proof's open-job inventory could not be read (#772); the
    /// first proof's failure stays [`UnprovenProof::JobInventory`].
    RecheckJobInventory,
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
}

/// Which part of a compound proof failed (#772), for a proof with more than one
/// sub-check. Reporting only: the decision is the proof's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnprovenDetail {
    /// The scratch root no longer resolves to the directory the pass pinned.
    RootChanged,
    /// The candidate is on another device than its root.
    DeviceDiffers,
    /// The kernel reports no mount id for the root or the candidate (macOS,
    /// FreeBSD and other non-Linux kernels), so their mount cannot be compared.
    MountIdUnavailable,
    /// The candidate is on another mount than its root.
    MountDiffers,
    /// The mount table (Linux `mountinfo`) is unreadable or not wholly
    /// understood, so no mount at or below the candidate can be ruled out.
    MountTableUnavailable,
    /// A mount sits at or below the candidate (`unproven_path` names it).
    MountBelow,
    /// The kernel keeps no handle on a descriptor that a rename cannot
    /// redirect (macOS, FreeBSD and other non-Linux kernels report its current
    /// name instead), so the git proof has no anchor to walk and is not
    /// completed (#1088).
    FdAnchorUnavailable,
    /// The root's allocation lock was held (an allocation in progress, or a
    /// child forked while it was open that has not yet exec'd), so nothing in
    /// the root was assessed and every target there is kept as found (#6210).
    AllocationLockHeld,
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
}

/// One registered build target and what the scratch pass decided about it.
///
/// A reader ignores fields it does not know, and decodes proof tokens it does
/// not know as `Unknown`, so a newer daemon's additions never fail a report
/// (#6134); [`SandboxBuildTargetsV1::validate_wire`] still bounds every field.
/// A daemon emits fields added after 5e6ac480 only to a request that opts in
/// (`include_proof_detail`, see [`SandboxBuildCacheReclaimReportWire::for_reader`]).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxBuildTargetV1 {
    /// The allocation's directory name under `build-targets` (never a path).
    pub name: String,
    pub state: SandboxBuildTargetState,
    /// A closed token naming why it stays or why it is reclaimable.
    pub reason: String,
    /// Closed token identifying the failed proof when reason is `not_provable_safe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproven_proof: Option<UnprovenProof>,
    /// Which sub-check of `unproven_proof` failed, when it has several (#772).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproven_detail: Option<UnprovenDetail>,
    /// The path the failed sub-check names (a mount below the target), when one
    /// exists (#772).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproven_path: Option<String>,
    /// Seconds since the newest write below it, when established.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    /// Allocated bytes, when the bounded walk covered it; a lower bound when
    /// `bytes_truncated` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// The bounded size walk stopped before covering the whole target (#772).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bytes_truncated: bool,
    /// The worktree the target was allocated for, when it was recorded (#646).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// An open job working in that worktree, when one is known (#646).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

/// The registered build targets one pass saw. Tolerant of unknown fields like
/// its entries (#6134).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxBuildTargetsV1 {
    /// Targets found, including those past the sample bound.
    pub total_count: u32,
    /// Bytes of targets a live consumer holds (a lower bound).
    pub live_bytes: u64,
    /// Bytes of targets the pass would reclaim.
    pub reclaimable_bytes: u64,
    /// Bytes of targets kept for a reason (a lower bound while an entry is
    /// `bytes_truncated` or has no `bytes`).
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
            if entry
                .unproven_path
                .as_deref()
                .is_some_and(|text| text.len() > 4096 || text.chars().any(char::is_control))
            {
                return Err("build-target unproven path is not a bounded path");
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
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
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
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
}

/// One stray sandbox `target/` directory and what the pass decided about it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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
pub struct SandboxStrayTargetsV1 {
    /// Strays found, including those past the sample bound.
    pub total_count: u32,
    /// Allocated bytes seen across the sampled entries (a lower bound).
    pub total_measured_bytes: u64,
    /// Bytes freed this pass.
    pub reclaimed_bytes: u64,
    /// Largest first, at most [`SANDBOX_STRAY_TARGETS_SAMPLES_MAX`].
    pub entries: Vec<SandboxStrayTargetV1>,
    /// Strays whose evidence this pass is incomplete (#908): a walk the pass
    /// deadline cut, or a size cut short, on every platform. It counts those
    /// past the sample bound too, so a pass is never silently incomplete.
    /// Absent (zero) in older reports and in the reply a deployed 5e6ac480
    /// reader gets ([`Self::legacy_projection`]).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub incomplete_count: u32,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

impl SandboxStrayTargetsV1 {
    /// Drops what the deployed 5e6ac480 contract cannot carry (#908): its
    /// stray report refuses unknown fields, so the incomplete count is left
    /// out. The entries and totals stay.
    pub fn legacy_projection(&mut self) {
        self.incomplete_count = 0;
    }

    pub fn validate_wire(&self) -> Result<(), &'static str> {
        if self.entries.len() > SANDBOX_STRAY_TARGETS_SAMPLES_MAX {
            return Err("stray-target sample is unbounded");
        }
        if self.incomplete_count > self.total_count {
            return Err("stray-target incomplete count exceeds the total");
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
    LegacyWorkerCache,
    /// A token this build does not know, from a newer daemon (#6134). Decoded,
    /// never emitted.
    #[serde(other)]
    Unknown,
}

/// One persistent scratch target and what the pass decided about it (#4050).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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

/// `skip_counts` as a map whose keys may include reasons this build does not
/// know: each decodes as `Unknown`, and their counts are summed (saturating)
/// instead of the last one replacing the others (#6134). A known reason keeps
/// the map's ordinary last-wins decoding, so no payload a daemon emits changes
/// meaning.
fn deserialize_skip_counts<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<SandboxBuildCacheReclaimSkipReason, u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct SkipCounts;

    impl<'de> serde::de::Visitor<'de> for SkipCounts {
        type Value = BTreeMap<SandboxBuildCacheReclaimSkipReason, u32>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a map of skip reason to count")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut counts = BTreeMap::new();
            while let Some((reason, count)) =
                map.next_entry::<SandboxBuildCacheReclaimSkipReason, u32>()?
            {
                if reason == SandboxBuildCacheReclaimSkipReason::Unknown {
                    let total = counts.entry(reason).or_insert(0u32);
                    *total = total.saturating_add(count);
                } else {
                    counts.insert(reason, count);
                }
            }
            Ok(counts)
        }
    }

    deserializer.deserialize_map(SkipCounts)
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
        // Several reasons of a newer daemon all decode as `Unknown` (#6134), so
        // the per-reason bound cannot apply to it; the shared bound still does.
        if matches!(
            refusal.reason,
            SandboxBuildCacheReclaimSkipReason::LiveConsumer
                | SandboxBuildCacheReclaimSkipReason::Unknown
        ) {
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

    /// The reply for a reader (#6134). A request that does not opt in to proof
    /// detail gets the projection the deployed 5e6ac480 reader decodes (its
    /// build-target entries refuse unknown fields and tokens):
    /// [`SandboxBuildTargetsV1::legacy_projection`] and, for its stray report,
    /// [`SandboxStrayTargetsV1::legacy_projection`] (#908). Old clients never
    /// send `include_proof_detail`, so they keep decoding a newer daemon's reply.
    #[must_use]
    pub fn for_reader(mut self, include_proof_detail: bool) -> Self {
        if include_proof_detail {
            return self;
        }
        let Self::V2(report) = &mut self else {
            return self;
        };
        if let Some(targets) = &mut report.build_targets {
            targets.legacy_projection();
        }
        if let Some(strays) = &mut report.stray_targets {
            strays.legacy_projection();
        }
        self
    }
}

impl SandboxBuildTargetsV1 {
    /// Drops what the deployed 5e6ac480 contract cannot carry (#6134): the
    /// proof sub-check, its path and the truncation mark. A final job-inventory
    /// failure becomes `job_inventory`, the token 5e6ac480 emitted for it, and a
    /// token this build does not know is left out. Sizes stay; one cut by the
    /// bounded walk is then shown as is, where 5e6ac480 showed none.
    pub fn legacy_projection(&mut self) {
        for entry in &mut self.entries {
            entry.unproven_detail = None;
            entry.unproven_path = None;
            entry.bytes_truncated = false;
            entry.unproven_proof = match entry.unproven_proof {
                Some(UnprovenProof::RecheckJobInventory) => Some(UnprovenProof::JobInventory),
                Some(UnprovenProof::Unknown) => None,
                other => other,
            };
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

#[cfg(test)]
mod deployed_5e6ac480;
#[cfg(test)]
mod f1bddf9c_reply;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stray_process_audit_preserves_legacy_reports_and_bounds_metadata() {
        let legacy = serde_json::json!({
            "total_count": 1, "total_measured_bytes": 8192, "reclaimed_bytes": 0,
            "entries": [{"name": "fixture", "kind": "detached", "outcome": "unreadable",
                "check": "stray_custody_unproven", "measured_bytes": 8192,
                "measured_truncated": false, "reclaimed_bytes": 0, "staged_pending": false}]
        });
        let mut report: SandboxStrayTargetsV1 = serde_json::from_value(legacy.clone()).unwrap();
        report.validate_wire().unwrap();
        assert_eq!(serde_json::to_value(&report).unwrap(), legacy);
        report.entries[0].process_scan = Some(SandboxStrayProcessScanV1 {
            refusal: SandboxStrayProcessRefusal::RefusedUnprovableResident,
            attempts: 1,
            elapsed_millis: 12,
            collection_complete: true,
            blocker_count: 1,
            blockers_truncated: false,
            blockers: vec![SandboxStrayProcessBlockerV1 {
                pid: Some(423),
                name: Some("loginwindow".into()),
                name_truncated: false,
                name_errno: None,
                platform_binary: Some(true),
                platform_binary_errno: None,
                metadata_identity_verified: true,
                proof: SandboxStrayProcessProof::EnvironmentWithheldOrEmpty,
                operation: "env".into(),
                errno: None,
            }],
        });
        report.validate_wire().unwrap();
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(
            value["entries"][0]["process_scan"]["refusal"],
            "refused_unprovable_resident"
        );
        assert_eq!(
            serde_json::from_value::<SandboxStrayTargetsV1>(value).unwrap(),
            report
        );
        report.entries[0].process_scan.as_mut().unwrap().blockers[0].name = Some("x".repeat(33));
        assert_eq!(
            report.validate_wire(),
            Err("stray-process metadata is not bounded")
        );
        let scan = report.entries[0].process_scan.as_mut().unwrap();
        scan.blockers[0].name = Some("loginwindow".into());
        scan.blockers = vec![scan.blockers[0].clone(); SANDBOX_STRAY_PROCESS_BLOCKERS_MAX + 1];
        scan.blocker_count = scan.blockers.len() as u32;
        assert_eq!(
            report.validate_wire(),
            Err("stray-process report has invalid bounds")
        );
    }

    #[test]
    fn only_per_pass_budgets_resume_next_pass() {
        let resuming: Vec<_> = SandboxBuildCacheReclaimSkipReason::ALL
            .into_iter()
            .filter(|reason| reason.resumes_next_pass())
            .map(SandboxBuildCacheReclaimSkipReason::as_str)
            .collect();
        assert_eq!(
            resuming,
            [
                "recovery_entry_budget",
                "filesystem_entry_budget",
                "byte_budget",
                "duration_budget",
            ]
        );
    }

    fn report() -> SandboxBuildCacheReclaimReport {
        let config = SandboxBuildCacheReclaimConfig {
            enabled: true,
            ttl_secs: 21_600,
            interval_secs: 3_600,
            high_watermark_pct: 85,
            low_watermark_pct: 75,
            max_candidates: 64,
        };
        let filesystem = SandboxFilesystemStats {
            total_bytes: 100,
            available_bytes: 40,
            used_bytes: 60,
            used_percent: 60,
        };
        SandboxBuildCacheReclaimReport {
            version: SANDBOX_BUILD_CACHE_REPORT_VERSION,
            dry_run: true,
            enabled: true,
            config,
            pressure_active_before: false,
            pressure_active_after: false,
            filesystem_before: filesystem,
            filesystem_after: filesystem,
            candidates_considered: 1,
            eligible_candidates: 1,
            skip_counts: BTreeMap::from([(SandboxBuildCacheReclaimSkipReason::TargetAbsent, 1)]),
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
            stop_reason: SandboxBuildCacheReclaimStopReason::AllRefused,
        }
    }

    #[test]
    fn sandbox_storage_report_round_trips_strictly() {
        let report = report();
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(
            serde_json::from_value::<SandboxBuildCacheReclaimReport>(value).unwrap(),
            report
        );
    }

    /// #6134: a missing or mistyped field still fails; a field or token from a
    /// newer daemon does not.
    #[test]
    fn sandbox_storage_report_rejects_malformed_shapes_and_tolerates_future_ones() {
        let mut value = serde_json::to_value(report()).unwrap();
        value.as_object_mut().unwrap().remove("version");
        assert!(serde_json::from_value::<SandboxBuildCacheReclaimReport>(value).is_err());

        let mut value = serde_json::to_value(report()).unwrap();
        value["dry_run"] = serde_json::json!("yes");
        assert!(serde_json::from_value::<SandboxBuildCacheReclaimReport>(value).is_err());

        let mut value = serde_json::to_value(report()).unwrap();
        value["stop_reason"] = serde_json::json!(7);
        assert!(serde_json::from_value::<SandboxBuildCacheReclaimReport>(value).is_err());

        let mut value = serde_json::to_value(report()).unwrap();
        value["future_field"] = serde_json::json!(true);
        value["config"]["future_knob"] = serde_json::json!(1);
        value["filesystem_after"]["future_inodes"] = serde_json::json!(5);
        value["stop_reason"] = serde_json::json!("future_reason");
        value["skip_counts"] = serde_json::json!({
            "target_absent": 1, "future_skip": 2, "other_future_skip": 3
        });
        let decoded = serde_json::from_value::<SandboxBuildCacheReclaimReport>(value)
            .unwrap()
            .validate_wire()
            .unwrap();
        assert_eq!(
            decoded.stop_reason,
            SandboxBuildCacheReclaimStopReason::Unknown
        );
        assert_eq!(
            decoded.skip_counts,
            BTreeMap::from([
                (SandboxBuildCacheReclaimSkipReason::TargetAbsent, 1),
                (SandboxBuildCacheReclaimSkipReason::Unknown, 5),
            ])
        );
        assert_eq!(decoded.config, report().config);
    }

    #[test]
    fn sandbox_storage_config_enforces_complete_bounds() {
        let base = report().config;
        assert_eq!(base.validate(), Ok(base));
        assert!(
            SandboxBuildCacheReclaimConfig {
                ttl_secs: 0,
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(
            SandboxBuildCacheReclaimConfig {
                interval_secs: 59,
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(
            SandboxBuildCacheReclaimConfig {
                high_watermark_pct: 75,
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(
            SandboxBuildCacheReclaimConfig {
                low_watermark_pct: 85,
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(
            SandboxBuildCacheReclaimConfig {
                max_candidates: 1025,
                ..base
            }
            .validate()
            .is_err()
        );

        let mut invalid = report();
        invalid.version = SANDBOX_BUILD_CACHE_REPORT_VERSION + 1;
        assert!(invalid.validate_wire().is_err());
        let mut invalid = report();
        invalid.config.ttl_secs = 0;
        assert!(invalid.validate_wire().is_err());
        let mut invalid = report();
        invalid.enabled = false;
        assert!(invalid.validate_wire().is_err());
    }

    fn report_v2() -> SandboxBuildCacheReclaimReportV2 {
        SandboxBuildCacheReclaimReportV2 {
            version: SANDBOX_BUILD_CACHE_REPORT_VERSION_V2,
            report: report(),
            candidate_sweep: SandboxTargetReclaimSweepV2 {
                cycle_before: 3,
                cycle_after: 3,
                cursor_before: Some(SandboxTargetReclaimKeyV2 {
                    updated_at: "2026-09-13T12:00:00.000000000Z".into(),
                    session_id: Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap(),
                }),
                cursor_after: Some(SandboxTargetReclaimKeyV2 {
                    updated_at: "2026-09-13T12:00:01.000000000Z".into(),
                    session_id: Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap(),
                }),
                upper_bound: Some(SandboxTargetReclaimKeyV2 {
                    updated_at: "2026-09-13T12:00:02.000000000Z".into(),
                    session_id: Uuid::parse_str("00000000-0000-4000-8000-000000000003").unwrap(),
                }),
                page_key_digest: format!("sha256:{}", "a".repeat(64)),
                reserved: true,
                wrapped: false,
            },
            recovery_sweep: SandboxTargetRecoverySweepV2 {
                cycle_before: 7,
                cycle_after: 8,
                cursor_before: Some("ff".into()),
                cursor_after: Some("00".into()),
                reserved: true,
                wrapped: true,
                entries_deleted: 12,
                residual_entries: Some(0),
                legacy_migrated: 1,
                nonprogress_count: 0,
                intent_sweep: Some(SandboxTargetReclaimIntentSweepV2 {
                    cycle_before: 7,
                    cycle_after: 7,
                    cursor_before: Some(41),
                    cursor_after: Some(42),
                    upper_bound: Some(48),
                    page_key_digest:
                        "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                            .into(),
                    reserved: true,
                    wrapped: false,
                }),
                intent_counts: Some(SandboxTargetReclaimIntentCountsV2 {
                    prepared: 2,
                    staged: 1,
                    deleting: 1,
                    completed: 9,
                    abandoned: 3,
                    stuck: None,
                }),
            },
            pass_contention: None,
            refusals: Vec::new(),
            shared_target: None,
            stray_targets: None,
            build_targets: None,
            idle_scratch_targets: None,
            computed_at: None,
            age_ms: None,
        }
    }

    fn refusal(
        reason: SandboxBuildCacheReclaimSkipReason,
        check: &str,
    ) -> SandboxBuildCacheReclaimRefusalV2 {
        SandboxBuildCacheReclaimRefusalV2 {
            session_id: Uuid::parse_str("00000000-0000-4000-8000-0000000000a1").unwrap(),
            custody_id: Uuid::parse_str("00000000-0000-4000-8000-0000000000b1").unwrap(),
            reason,
            check: check.to_string(),
        }
    }

    #[test]
    fn skip_reason_as_str_is_the_serde_spelling_for_every_variant() {
        for reason in SandboxBuildCacheReclaimSkipReason::ALL {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::json!(reason.as_str())
            );
            assert_eq!(
                serde_json::from_value::<SandboxBuildCacheReclaimSkipReason>(serde_json::json!(
                    reason.as_str()
                ))
                .unwrap(),
                reason
            );
        }
        let names: std::collections::BTreeSet<_> = SandboxBuildCacheReclaimSkipReason::ALL
            .iter()
            .map(|reason| reason.as_str())
            .collect();
        assert_eq!(names.len(), SandboxBuildCacheReclaimSkipReason::ALL.len());
    }

    #[test]
    fn reclaim_check_token_names_the_check_and_sanitizes_its_subject() {
        let plain = SandboxReclaimCheck::new("git_branch_mismatch");
        assert_eq!(plain.token(), "git_branch_mismatch");
        assert_eq!(plain.subject(), None);

        let entry = SandboxReclaimCheck::with_subject("target_entry_unrecognized", "lander");
        assert_eq!(entry.token(), "target_entry_unrecognized:lander");
        assert_eq!(entry.name(), "target_entry_unrecognized");

        // Separators, whitespace, control and non-ASCII bytes never reach the wire.
        let hostile = SandboxReclaimCheck::with_subject("x", "a:b c\nd\u{e9}");
        assert!(hostile.token().bytes().all(|byte| byte.is_ascii_graphic()));
        assert_eq!(hostile.token().matches(':').count(), 1);

        let long = SandboxReclaimCheck::with_subject("x", "n".repeat(500));
        assert_eq!(
            long.subject().map(str::len),
            Some(SANDBOX_RECLAIM_CHECK_SUBJECT_MAX)
        );
        assert!(long.token().len() <= SANDBOX_RECLAIM_CHECK_TOKEN_MAX);
    }

    #[test]
    fn sandbox_storage_v2_refusal_samples_round_trip_stay_bounded_and_default_empty() {
        use SandboxBuildCacheReclaimSkipReason as Reason;
        let mut v2 = report_v2();
        v2.refusals = vec![
            refusal(
                Reason::TargetUnrecognizedContent,
                "target_entry_unrecognized:lander",
            ),
            refusal(Reason::GitOrRootIdentityRefusal, "git_branch_mismatch"),
        ];
        let value = serde_json::to_value(&v2).unwrap();
        let decoded = serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(value)
            .unwrap()
            .validate_wire()
            .unwrap();
        assert_eq!(decoded.v2().unwrap().refusals.len(), 2);

        // A payload from before #1575 has no `refusals` key and decodes empty.
        let mut legacy = serde_json::to_value(report_v2()).unwrap();
        assert!(legacy.get("refusals").is_none());
        legacy.as_object_mut().unwrap().remove("refusals");
        let legacy = serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(legacy).unwrap();
        assert!(legacy.v2().unwrap().refusals.is_empty());

        let mut too_many = report_v2();
        too_many.refusals = (0..=SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_MAX)
            .map(|_| refusal(Reason::TargetAbsent, "target_absent"))
            .collect();
        assert!(too_many.validate_wire().is_err());

        let mut one_noisy_reason = report_v2();
        one_noisy_reason.refusals = (0..=SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_PER_REASON)
            .map(|_| refusal(Reason::TargetAbsent, "target_absent"))
            .collect();
        assert!(one_noisy_reason.validate_wire().is_err());

        // Live consumers are named in full, past the per-reason sample, up to
        // their own bound (#3364).
        let mut all_live = report_v2();
        all_live.refusals = (0..SANDBOX_BUILD_CACHE_LIVE_CONSUMER_SAMPLES_MAX)
            .map(|_| refusal(Reason::LiveConsumer, "live_consumer:enabled_wake"))
            .collect();
        all_live.refusals.extend(
            (0..SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_PER_REASON)
                .map(|_| refusal(Reason::TargetAbsent, "target_absent")),
        );
        assert!(all_live.clone().validate_wire().is_ok());
        assert!(sandbox_refusal_samples_full(
            &all_live.refusals,
            Reason::LiveConsumer
        ));
        // Fifteen fenced candidates are all named, not four.
        let fifteen: Vec<_> = (0..15)
            .map(|_| refusal(Reason::LiveConsumer, "live_consumer:enabled_wake"))
            .collect();
        assert!(!sandbox_refusal_samples_full(
            &fifteen,
            Reason::LiveConsumer
        ));
        assert!(!sandbox_refusal_samples_full(
            &fifteen,
            Reason::TargetAbsent
        ));
        all_live
            .refusals
            .push(refusal(Reason::LiveConsumer, "live_consumer:enabled_wake"));
        assert!(all_live.validate_wire().is_err());

        let mut bad_token = report_v2();
        bad_token.refusals = vec![refusal(Reason::LiveConsumer, "has space")];
        assert!(bad_token.validate_wire().is_err());
        let mut empty_token = report_v2();
        empty_token.refusals = vec![refusal(Reason::LiveConsumer, "")];
        assert!(empty_token.validate_wire().is_err());
    }

    #[test]
    fn sandbox_storage_v2_round_trips_and_v1_remains_decodable() {
        let v2 = report_v2();
        let value = serde_json::to_value(&v2).unwrap();
        assert_eq!(
            serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(value)
                .unwrap()
                .validate_wire()
                .unwrap(),
            SandboxBuildCacheReclaimReportWire::V2(v2)
        );

        let v1 = report();
        let historical = serde_json::to_value(&v1).unwrap();
        assert_eq!(
            serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(historical)
                .unwrap()
                .validate_wire()
                .unwrap(),
            SandboxBuildCacheReclaimReportWire::V1(v1)
        );

        let mut historical_v2 = serde_json::to_value(report_v2()).unwrap();
        historical_v2["recovery_sweep"]
            .as_object_mut()
            .unwrap()
            .remove("intent_sweep");
        historical_v2["recovery_sweep"]
            .as_object_mut()
            .unwrap()
            .remove("intent_counts");
        let SandboxBuildCacheReclaimReportWire::V2(historical_v2) =
            serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(historical_v2)
                .unwrap()
                .validate_wire()
                .unwrap()
        else {
            panic!("historical V2 decoded as V1");
        };
        assert!(historical_v2.recovery_sweep.intent_sweep.is_none());
        assert!(historical_v2.recovery_sweep.intent_counts.is_none());
    }

    #[test]
    fn sandbox_storage_v2_rejects_cursor_and_version_drift() {
        let mut invalid = report_v2();
        invalid.version = 1;
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        invalid.candidate_sweep.cycle_after = 5;
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        invalid.candidate_sweep.page_key_digest = "sha256:ABC".into();
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        invalid.candidate_sweep.cursor_after = invalid.candidate_sweep.cursor_before.clone();
        invalid
            .candidate_sweep
            .cursor_before
            .as_mut()
            .unwrap()
            .session_id = Uuid::parse_str("00000000-0000-4000-8000-000000000004").unwrap();
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        invalid.candidate_sweep.reserved = false;
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        invalid.candidate_sweep.wrapped = true;
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        invalid.recovery_sweep.cursor_after = Some("80".into());
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        invalid
            .recovery_sweep
            .intent_sweep
            .as_mut()
            .unwrap()
            .page_key_digest = "sha256:ABC".into();
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        let intent = invalid.recovery_sweep.intent_sweep.as_mut().unwrap();
        intent.cursor_after = intent.cursor_before.map(|cursor| cursor - 1);
        assert!(invalid.validate_wire().is_err());

        let mut invalid = report_v2();
        invalid
            .recovery_sweep
            .intent_sweep
            .as_mut()
            .unwrap()
            .upper_bound = None;
        assert!(invalid.validate_wire().is_err());

        // A future field does not fail the envelope (#6134); the bounds do.
        let mut value = serde_json::to_value(report_v2()).unwrap();
        value["future_field"] = serde_json::json!(true);
        value["candidate_sweep"]["page_key_digest"] = serde_json::json!("sha256:ABC");
        assert_eq!(
            serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(value)
                .unwrap()
                .validate_wire(),
            Err("sandbox target-cache page-key digest is not canonical")
        );
    }

    #[test]
    fn sandbox_storage_v2_allows_independent_legacy_progress_and_fsync_uncertainty() {
        let mut legacy = report_v2();
        legacy.recovery_sweep.cycle_after = legacy.recovery_sweep.cycle_before;
        legacy.recovery_sweep.cursor_after = legacy.recovery_sweep.cursor_before.clone();
        legacy.recovery_sweep.reserved = false;
        legacy.recovery_sweep.wrapped = false;
        legacy.recovery_sweep.entries_deleted = 0;
        legacy.recovery_sweep.residual_entries = None;
        legacy.recovery_sweep.legacy_migrated = 3;
        assert!(legacy.validate_wire().is_ok());

        let mut uncertain = report_v2();
        uncertain.recovery_sweep.cycle_after = uncertain.recovery_sweep.cycle_before;
        uncertain.recovery_sweep.cursor_after = None;
        uncertain.recovery_sweep.reserved = false;
        uncertain.recovery_sweep.wrapped = false;
        uncertain.recovery_sweep.entries_deleted = 0;
        uncertain.recovery_sweep.residual_entries = None;
        assert!(uncertain.validate_wire().is_ok());
    }

    #[test]
    fn sandbox_storage_v2_rejects_unreserved_deletion_and_impossible_residual() {
        let mut deletion = report_v2();
        deletion.recovery_sweep.cycle_after = deletion.recovery_sweep.cycle_before;
        deletion.recovery_sweep.cursor_after = deletion.recovery_sweep.cursor_before.clone();
        deletion.recovery_sweep.reserved = false;
        deletion.recovery_sweep.wrapped = false;
        deletion.recovery_sweep.entries_deleted = 1;
        deletion.recovery_sweep.residual_entries = None;
        assert!(deletion.validate_wire().is_err());

        let mut impossible = report_v2();
        impossible.recovery_sweep.residual_entries = Some(0);
        impossible.recovery_sweep.nonprogress_count = 1;
        assert!(impossible.validate_wire().is_err());
    }

    /// A report carrying every build-target field and token added after the
    /// deployed 5e6ac480 contract (#772): the mount detail macOS emits for
    /// every kept target, a path, a cut size and the final job-inventory proof.
    pub(super) fn rich_report() -> SandboxBuildCacheReclaimReportWire {
        let kept = |name: &str, proof: UnprovenProof| SandboxBuildTargetV1 {
            name: name.into(),
            state: SandboxBuildTargetState::Kept,
            reason: "not_provable_safe".into(),
            unproven_proof: Some(proof),
            unproven_detail: Some(UnprovenDetail::MountIdUnavailable),
            unproven_path: Some("/Volumes/build/below".into()),
            idle_secs: Some(3600),
            bytes: Some(11 << 30),
            bytes_truncated: true,
            worktree: Some("/Users/op/.rsi/sandboxes/a".into()),
            job_id: None,
        };
        let mut v2 = report_v2();
        v2.build_targets = Some(SandboxBuildTargetsV1 {
            total_count: 2,
            live_bytes: 0,
            reclaimable_bytes: 0,
            kept_bytes: 22 << 30,
            entries: vec![
                kept("rsi-build-0001", UnprovenProof::FilesystemBoundary),
                kept("rsi-build-0002", UnprovenProof::RecheckJobInventory),
            ],
        });
        SandboxBuildCacheReclaimReportWire::V2(v2)
            .validate_wire()
            .unwrap()
    }

    /// What a deployed 5e6ac480 TUI does with a reply: decode, then validate.
    pub(super) fn deployed_decode(
        value: serde_json::Value,
    ) -> Result<deployed_5e6ac480::SandboxBuildCacheReclaimReportWire, String> {
        serde_json::from_value::<deployed_5e6ac480::SandboxBuildCacheReclaimReportWire>(value)
            .map_err(|error| error.to_string())?
            .validate_wire()
            .map_err(str::to_string)
    }

    /// #6134: an opted-in reply carries the proof detail, and the new decoder
    /// reads it, ignores a field from a newer daemon and decodes a token it does
    /// not know as `unknown`, while `validate_wire` keeps its bounds.
    #[test]
    fn opt_in_reply_decodes_with_the_new_reader() {
        let reply = serde_json::to_value(rich_report().for_reader(true)).unwrap();
        assert_eq!(
            reply["build_targets"]["entries"][1]["unproven_proof"],
            "recheck_job_inventory"
        );
        let decoded = serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(reply.clone())
            .unwrap()
            .validate_wire()
            .unwrap();
        assert_eq!(decoded, rich_report());

        let mut future = reply.clone();
        let entry = &mut future["build_targets"]["entries"][0];
        entry["future_field"] = serde_json::json!({"nested": true});
        entry["unproven_proof"] = serde_json::json!("future_proof");
        entry["unproven_detail"] = serde_json::json!("future_detail");
        future["build_targets"]["future_total"] = serde_json::json!(1);
        let decoded = serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(future)
            .unwrap()
            .validate_wire()
            .unwrap();
        let targets = decoded.v2().unwrap().build_targets.as_ref().unwrap();
        assert_eq!(
            targets.entries[0].unproven_proof,
            Some(UnprovenProof::Unknown)
        );
        assert_eq!(
            targets.entries[0].unproven_detail,
            Some(UnprovenDetail::Unknown)
        );
        assert_eq!(targets.entries[0].name, "rsi-build-0001");
        // An unknown token never reaches a deployed reader.
        let legacy = serde_json::to_value(decoded.for_reader(false)).unwrap();
        assert!(deployed_decode(legacy).is_ok());

        let mut unbounded = reply;
        unbounded["build_targets"]["entries"][0]["unproven_path"] =
            serde_json::json!("/mnt/\u{7}bell");
        assert!(
            serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(unbounded)
                .unwrap()
                .validate_wire()
                .is_err()
        );
    }

    /// A pass that cut more strays than the sample names (#908): 70 incomplete
    /// of 80, 64 named. Every one is a deadline cut, the shape slice 2 (#904)
    /// reports.
    fn over_cap_stray_report() -> SandboxBuildCacheReclaimReportWire {
        let cut = |index: usize| SandboxStrayTargetV1 {
            name: format!("{index:08x}-0000-4000-8000-000000000908"),
            kind: SandboxStrayTargetKind::Orphan,
            session_id: None,
            outcome: SandboxSharedTargetReclaimOutcome::Unreadable,
            check: Some("duration_budget".into()),
            process_scan: None,
            idle_secs: None,
            measured_bytes: 0,
            measured_truncated: true,
            reclaimed_bytes: 0,
            staged_pending: false,
        };
        let mut v2 = report_v2();
        v2.stray_targets = Some(SandboxStrayTargetsV1 {
            total_count: 80,
            total_measured_bytes: 0,
            reclaimed_bytes: 0,
            entries: (0..SANDBOX_STRAY_TARGETS_SAMPLES_MAX).map(cut).collect(),
            incomplete_count: 70,
        });
        SandboxBuildCacheReclaimReportWire::V2(v2)
            .validate_wire()
            .unwrap()
    }

    /// #908: the incomplete-stray count reaches a new reader, and the default
    /// reply a deployed 5e6ac480 reader (whose stray report refuses unknown
    /// fields) decodes is the old shape with the same entries and totals.
    #[test]
    fn the_incomplete_stray_count_reaches_new_readers_and_stays_out_of_the_5e6ac480_reply() {
        let rich = serde_json::to_value(over_cap_stray_report()).unwrap();
        // Why the projection exists: the deployed reader refuses the count.
        assert!(deployed_decode(rich).is_err());

        let opted_in = serde_json::to_value(over_cap_stray_report().for_reader(true)).unwrap();
        assert_eq!(opted_in["stray_targets"]["incomplete_count"], 70);
        let decoded = decode_wire(opted_in);
        let strays = decoded.v2().unwrap().stray_targets.as_ref().unwrap();
        assert_eq!(strays.incomplete_count, 70);
        assert_eq!(strays.total_count, 80);

        let reply = serde_json::to_value(over_cap_stray_report().for_reader(false)).unwrap();
        let deployed = deployed_decode(reply.clone()).unwrap();
        let deployed_5e6ac480::SandboxBuildCacheReclaimReportWire::V2(v2) = deployed else {
            panic!("the default reply decoded as V1");
        };
        let old = v2.stray_targets.unwrap();
        assert_eq!(old.total_count, 80);
        assert_eq!(old.entries.len(), SANDBOX_STRAY_TARGETS_SAMPLES_MAX);
        assert_eq!(old.entries[0].check.as_deref(), Some("duration_budget"));
        // A new reader of the default reply decodes it too.
        assert_eq!(
            decode_wire(reply)
                .v2()
                .unwrap()
                .stray_targets
                .as_ref()
                .unwrap()
                .total_count,
            80
        );
    }

    /// #908: a count above the total is refused at the wire.
    #[test]
    fn an_incomplete_stray_count_above_the_total_is_refused() {
        let mut value = serde_json::to_value(over_cap_stray_report()).unwrap();
        value["stray_targets"]["incomplete_count"] = serde_json::json!(81);
        let decoded = serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(value).unwrap();
        assert_eq!(
            decoded.validate_wire().err(),
            Some("stray-target incomplete count exceeds the total")
        );
    }

    /// The opted-in reply a daemon at f1bddf9c (the baseline of #6134's
    /// tolerant-reader change) emits, with every report section and optional
    /// field present. `f1bddf9c_reply_decodes_unchanged` proves it is exactly
    /// that emitter's output: this change does not touch serialization, and
    /// the round trip through the current types reproduces it byte for byte.
    pub(super) fn f1bddf9c_reply() -> serde_json::Value {
        serde_json::from_str(super::f1bddf9c_reply::F1BDDF9C_REPLY).unwrap()
    }

    pub(super) fn decode_wire(value: serde_json::Value) -> SandboxBuildCacheReclaimReportWire {
        serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(value)
            .unwrap()
            .validate_wire()
            .unwrap()
    }

    /// Adds `future_field` to every object of a report except the
    /// `skip_counts` map, whose keys are reasons.
    fn add_future_fields(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                for (key, child) in object.iter_mut() {
                    if key != "skip_counts" {
                        add_future_fields(child);
                    }
                }
                object.insert(
                    "future_field".into(),
                    serde_json::json!({"nested": [1, "two"]}),
                );
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(add_future_fields),
            _ => {}
        }
    }

    /// #6134: every report type ignores a field it does not know, at every
    /// depth, and every report enum decodes a token it does not know as
    /// `Unknown`; `validate_wire` still passes, and the known values are kept.
    #[test]
    fn future_fields_and_unknown_tokens_decode_in_every_report_type() {
        let mut future = f1bddf9c_reply();
        add_future_fields(&mut future);
        let token = serde_json::json!("future_token");
        future["report"]["stop_reason"] = token.clone();
        future["report"]["skip_counts"]["future_token"] = serde_json::json!(4);
        future["pass_contention"] = token.clone();
        future["refusals"][1]["reason"] = token.clone();
        future["shared_target"]["outcome"] = token.clone();
        let stray = &mut future["stray_targets"]["entries"][0];
        stray["kind"] = token.clone();
        stray["outcome"] = token.clone();
        stray["process_scan"]["refusal"] = token.clone();
        stray["process_scan"]["blockers"][0]["proof"] = token.clone();
        let target = &mut future["build_targets"]["entries"][0];
        target["state"] = token.clone();
        target["unproven_proof"] = token.clone();
        target["unproven_detail"] = token.clone();
        future["idle_scratch_targets"]["entries"][0]["kind"] = token.clone();

        let decoded = decode_wire(future);
        let v2 = decoded.v2().unwrap();
        assert_eq!(
            v2.report.stop_reason,
            SandboxBuildCacheReclaimStopReason::Unknown
        );
        assert_eq!(
            v2.report.skip_counts[&SandboxBuildCacheReclaimSkipReason::Unknown],
            4
        );
        assert_eq!(
            v2.report.skip_counts[&SandboxBuildCacheReclaimSkipReason::LiveConsumer],
            2
        );
        assert_eq!(
            v2.pass_contention,
            Some(SandboxBuildCacheReclaimPassContentionV2::Unknown)
        );
        assert_eq!(
            v2.refusals[1].reason,
            SandboxBuildCacheReclaimSkipReason::Unknown
        );
        assert_eq!(
            v2.shared_target.as_ref().unwrap().outcome,
            SandboxSharedTargetReclaimOutcome::Unknown
        );
        let stray = &v2.stray_targets.as_ref().unwrap().entries[0];
        assert_eq!(stray.kind, SandboxStrayTargetKind::Unknown);
        assert_eq!(stray.outcome, SandboxSharedTargetReclaimOutcome::Unknown);
        let scan = stray.process_scan.as_ref().unwrap();
        assert_eq!(scan.refusal, SandboxStrayProcessRefusal::Unknown);
        assert_eq!(scan.blockers[0].proof, SandboxStrayProcessProof::Unknown);
        assert_eq!(scan.blockers[0].name.as_deref(), Some("loginwindow"));
        let target = &v2.build_targets.as_ref().unwrap().entries[0];
        assert_eq!(target.state, SandboxBuildTargetState::Unknown);
        assert_eq!(target.unproven_proof, Some(UnprovenProof::Unknown));
        assert_eq!(target.unproven_detail, Some(UnprovenDetail::Unknown));
        assert_eq!(target.bytes, Some(11 << 30));
        assert_eq!(
            v2.idle_scratch_targets.as_ref().unwrap().entries[0].kind,
            SandboxIdleScratchKind::Unknown
        );
        assert_eq!(v2.recovery_sweep.residual_entries, Some(4));
        assert_eq!(v2.age_ms, Some(250));

        // A V1 report with future fields stays V1.
        let mut v1 = serde_json::to_value(report()).unwrap();
        add_future_fields(&mut v1);
        assert_eq!(
            decode_wire(v1),
            SandboxBuildCacheReclaimReportWire::V1(report())
        );
    }

    /// #6134: several new reasons all decode as `Unknown`, so the per-reason
    /// sample bound does not apply to it; the shared bound does.
    #[test]
    fn unknown_refusal_reasons_keep_only_the_shared_sample_bound() {
        let mut v2 = serde_json::to_value(report_v2()).unwrap();
        let unknown = |index: usize| {
            serde_json::json!({
                "session_id": "00000000-0000-4000-8000-0000000000a1",
                "custody_id": "00000000-0000-4000-8000-0000000000b1",
                "reason": format!("future_reason_{}", index % 3),
                "check": "future_check",
            })
        };
        v2["refusals"] = (0..SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_PER_REASON * 3)
            .map(unknown)
            .collect();
        let decoded = decode_wire(v2.clone());
        assert_eq!(
            decoded.v2().unwrap().refusals.len(),
            SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_PER_REASON * 3
        );

        v2["refusals"] = (0..=SANDBOX_BUILD_CACHE_REFUSAL_SAMPLES_MAX)
            .map(unknown)
            .collect();
        assert_eq!(
            serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(v2)
                .unwrap()
                .validate_wire(),
            Err("sandbox target-cache refusal sample is unbounded")
        );
    }
}
