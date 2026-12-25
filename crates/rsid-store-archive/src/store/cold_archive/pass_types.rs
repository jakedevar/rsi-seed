use super::ColdSettings;
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::Duration;
use uuid::Uuid;

/// How a run ended.
#[derive(Debug, Clone, Default)]
pub struct RunSummary {
    pub outcome: &'static str,
    pub sessions_staged: i64,
    pub sessions_moved: i64,
    pub events_moved: i64,
    pub provenance_moved: i64,
    /// Pages the incremental reclaim after a move returned to the file system.
    pub pages_reclaimed: i64,
    pub raw_bytes: i64,
    pub compressed_bytes: i64,
    pub holds_json: String,
    pub live_bytes_after: Option<i64>,
    pub error_code: Option<String>,
    pub error_detail: Option<String>,
}

/// Failures listed in a report.
pub const MAX_LISTED_ERRORS: usize = 20;

/// Lowers the calling thread to the lowest CPU and idle I/O priority, so a pass
/// never competes with the operator's desktop or the daemon's own work. Linux
/// only; elsewhere a pass relies on its batch sleeps. Call it from the pass's
/// own thread, never from a pooled worker.
pub fn lower_current_thread_priority() {
    #[cfg(target_os = "linux")]
    {
        use nix::libc;
        // SAFETY: gettid, setpriority and ioprio_set take plain integers and
        // touch only the calling thread's scheduling state.
        unsafe {
            let tid = libc::syscall(libc::SYS_gettid);
            if tid > 0 {
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                let who = tid as libc::id_t;
                libc::setpriority(libc::PRIO_PROCESS, who, 19);
                // IOPRIO_WHO_PROCESS = 1; IOPRIO_CLASS_IDLE = 3, shifted by 13.
                let ioprio_idle: libc::c_long = 3 << 13;
                let who_process: libc::c_long = 1;
                libc::syscall(libc::SYS_ioprio_set, who_process, tid, ioprio_idle);
            }
        }
    }
}

/// Bounds of one pass.
#[derive(Debug, Clone)]
pub struct PassLimits {
    /// Sessions per batch before the pass yields.
    pub batch_max_sessions: usize,
    /// Raw bytes per batch before the pass yields.
    pub batch_max_raw_bytes: u64,
    /// Wall-clock budget; the next pass resumes where this one stopped.
    pub wall_budget: Duration,
    /// Sleep between batches.
    pub batch_sleep: Duration,
    /// Sleep between checks of a closed batch gate.
    pub gate_poll: Duration,
}

impl Default for PassLimits {
    fn default() -> Self {
        Self {
            batch_max_sessions: 32,
            batch_max_raw_bytes: 64 * 1024 * 1024,
            wall_budget: Duration::from_secs(10 * 60),
            batch_sleep: Duration::from_millis(250),
            gate_poll: Duration::from_secs(5),
        }
    }
}

/// Everything a pass needs besides the store and the read connection.
pub struct PassParams<'a> {
    pub run_id: Uuid,
    pub settings: &'a ColdSettings,
    pub limits: PassLimits,
    /// Asked before each batch: `false` holds the pass (host load).
    pub batch_gate: Option<&'a dyn Fn() -> bool>,
    /// Asked at every safe boundary (between sessions, between batches, while
    /// the gate is closed): `true` stops the pass there. The daemon raises it
    /// when a supervised restart starts to drain, so the pass settles and its
    /// SQLite handles close before the compaction helper opens the database. A
    /// cancelled pass is a partial pass (`budget_exhausted` and `cancelled`),
    /// never a failure: what it staged and moved stays, the rest waits.
    pub cancel: Option<&'a dyn Fn() -> bool>,
}

impl PassParams<'_> {
    pub fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|cancel| cancel())
    }
}

/// One failed session in a report.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionError {
    pub session_id: String,
    pub code: String,
}

/// What a stage pass did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct StageReport {
    pub sessions_examined: u64,
    /// Sessions whose chunks are written and verified by this pass.
    pub sessions_staged: u64,
    /// Of those, the ones whose chunks an earlier pass had already written.
    pub sessions_resumed: u64,
    /// Sessions skipped because nothing changed since their last verification.
    pub sessions_unchanged: u64,
    /// Sessions with no movable row.
    pub sessions_empty: u64,
    pub sessions_failed: u64,
    pub unreadable_timestamps: u64,
    /// Held sessions by reason (`HOLD_CODES`), plus `state_busy`.
    pub holds: BTreeMap<String, u64>,
    pub events_staged: u64,
    pub provenance_staged: u64,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
    /// Chunks this pass added to an archive file.
    pub chunks_written: u64,
    pub verify_errors: u64,
    pub batches: u64,
    pub budget_exhausted: bool,
    /// The pass stopped at a safe boundary because the daemon asked it to
    /// ([`PassParams::cancel`]); implies `budget_exhausted`.
    pub cancelled: bool,
    pub errors: Vec<SessionError>,
    /// What P6 did (a move pass only).
    pub moved: MoveStats,
    /// Why a move pass stopped deleting after it had already moved sessions
    /// (no qualifying backup before a later transaction). The pass keeps what it
    /// committed and reports this as its error; a pass that moved nothing
    /// returns the refusal as its error instead.
    pub move_refused: Option<MoveRefusal>,
}

/// A later deleting transaction the pass refused to open.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MoveRefusal {
    pub code: String,
    pub detail: String,
}

/// What P6 did in a move pass.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MoveStats {
    pub sessions_moved: u64,
    pub events_moved: u64,
    pub provenance_moved: u64,
    /// Sessions an earlier pass staged whose chunks this pass read back again
    /// before it moved them (GM condition 1).
    pub sessions_reverified: u64,
    pub move_batches: u64,
    /// Sessions this pass verified (or re-verified) that were not admitted to a
    /// delete transaction (the host-load gate was closed, the wall budget or a
    /// cancel ended the pass, or no backup qualified). They stay `staged` with
    /// every row intact; the next pass reads them back again before it moves
    /// them.
    pub sessions_deferred: u64,
    /// The longest time one move batch held the store, in milliseconds.
    pub max_batch_lock_ms: u64,
    /// The backup the pass relied on, and whether it took that copy itself.
    pub backup: Option<String>,
    pub backup_produced: bool,
}

impl StageReport {
    /// The run row for this report.
    #[must_use]
    pub fn run_summary(&self, live_bytes_after: Option<i64>) -> RunSummary {
        let clean =
            !self.budget_exhausted && self.sessions_failed == 0 && self.move_refused.is_none();
        RunSummary {
            outcome: if clean { "completed" } else { "partial" },
            sessions_staged: i64::try_from(self.sessions_staged).unwrap_or(i64::MAX),
            sessions_moved: i64::try_from(self.moved.sessions_moved).unwrap_or(i64::MAX),
            events_moved: i64::try_from(self.moved.events_moved).unwrap_or(i64::MAX),
            provenance_moved: i64::try_from(self.moved.provenance_moved).unwrap_or(i64::MAX),
            pages_reclaimed: 0,
            raw_bytes: i64::try_from(self.raw_bytes).unwrap_or(i64::MAX),
            compressed_bytes: i64::try_from(self.compressed_bytes).unwrap_or(i64::MAX),
            holds_json: serde_json::to_string(&self.holds).unwrap_or_else(|_| "{}".into()),
            live_bytes_after,
            error_code: self
                .move_refused
                .as_ref()
                .map(|refusal| refusal.code.clone())
                .or_else(|| self.errors.first().map(|error| error.code.clone())),
            error_detail: self
                .move_refused
                .as_ref()
                .map(|refusal| refusal.detail.clone())
                .or_else(|| {
                    self.errors.first().map(|error| {
                        format!(
                            "{} session(s) failed; first: {} ({})",
                            self.sessions_failed, error.session_id, error.code
                        )
                    })
                }),
        }
    }

    pub fn hold(&mut self, reason: &str) {
        *self.holds.entry(reason.to_string()).or_default() += 1;
    }

    /// The pass ends before it ran out of work: its wall budget is spent, or the
    /// daemon asked it to stop.
    pub fn stop_early(&mut self, params: &PassParams<'_>) {
        self.budget_exhausted = true;
        self.cancelled |= params.cancelled();
    }

    pub fn fail(&mut self, session_id: &str, code: &str) {
        self.sessions_failed += 1;
        if self.errors.len() < MAX_LISTED_ERRORS {
            self.errors.push(SessionError {
                session_id: session_id.to_string(),
                code: code.to_string(),
            });
        }
    }
}

/// What a verify pass did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct VerifyReport {
    pub sessions_checked: u64,
    pub sessions_ok: u64,
    pub sessions_failed: u64,
    pub files_checked: u64,
    pub files_missing: u64,
    /// Chunks no index row refers to (append-only garbage of a crashed pass).
    pub orphan_chunks: u64,
    pub orphan_bytes: u64,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
    /// Batches the pass yielded after (the same throttle the stage pass obeys).
    pub batches: u64,
    pub budget_exhausted: bool,
    /// Stopped at a safe boundary on the daemon's request; implies
    /// `budget_exhausted`.
    pub cancelled: bool,
    pub errors: Vec<SessionError>,
}

impl VerifyReport {
    /// The run row for this report.
    #[must_use]
    pub fn run_summary(&self, live_bytes_after: Option<i64>) -> RunSummary {
        let clean = !self.budget_exhausted && self.sessions_failed == 0 && self.files_missing == 0;
        RunSummary {
            outcome: if clean { "completed" } else { "partial" },
            sessions_staged: i64::try_from(self.sessions_ok).unwrap_or(i64::MAX),
            sessions_moved: 0,
            events_moved: 0,
            provenance_moved: 0,
            pages_reclaimed: 0,
            raw_bytes: i64::try_from(self.raw_bytes).unwrap_or(i64::MAX),
            compressed_bytes: i64::try_from(self.compressed_bytes).unwrap_or(i64::MAX),
            holds_json: "{}".into(),
            live_bytes_after,
            error_code: self.errors.first().map(|error| error.code.clone()),
            error_detail: (!clean).then(|| {
                format!(
                    "{} session(s) failed, {} file(s) missing, {} orphan chunk(s)",
                    self.sessions_failed, self.files_missing, self.orphan_chunks
                )
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_refusal_preserves_the_committed_counts_in_the_run_summary() {
        let mut report = StageReport::default();
        report.moved.sessions_moved = 2;
        report.moved.events_moved = 3;
        report.move_refused = Some(MoveRefusal {
            code: "cold_archive_backup_stale".into(),
            detail: "backup expired between batches".into(),
        });

        let summary = report.run_summary(Some(512));
        assert_eq!(summary.outcome, "partial");
        assert_eq!(summary.sessions_moved, 2);
        assert_eq!(summary.events_moved, 3);
        assert_eq!(summary.live_bytes_after, Some(512));
        assert_eq!(
            summary.error_code.as_deref(),
            Some("cold_archive_backup_stale")
        );
    }
}
