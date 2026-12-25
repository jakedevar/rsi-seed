//! Pure disk-hold notice contracts shared by persistence and reserve accounting.

use crate::agent_jobs::{JobHoldReclaimV1, JobHoldReservationV1};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

/// `record_kind` of the notice.
pub const DISK_HOLD_NOTICE: &str = "disk_floor_hold";
/// Subject prefix of the project-wide manager notice: `disk_floor_hold:<job>`.
pub const DISK_HOLD_SUBJECT_PREFIX: &str = "disk_floor_hold:";

/// A shortfall under this is small (#491, #1077): one finished sandbox's target
/// or one reclaim pass covers it, and at a GiB of rounding the figures hide how
/// near the job is (free sat 0.2 GB under a 36.3 GB need for an hour), so the
/// text gives the exact bytes.
pub const SMALL_SHORTFALL_BYTES: u64 = 2 * (1 << 30);

/// `bytes` as GiB, or as MiB under one GiB, so a small shortfall never reads as
/// `0.0 GiB`.
#[must_use]
pub fn bytes_phrase(bytes: u64) -> String {
    if bytes < 1 << 30 {
        return format!("{:.0} MiB", bytes as f64 / (1u64 << 20) as f64);
    }
    format!("{:.1} GiB", bytes as f64 / 1_073_741_824.0)
}

// #1148: what holds disk space when no lane of the reclaim pass can take any.
pub const OUTSIDE_RECLAIM_LANES: &str = "live sandboxes' sources and targets, job logs, staging, the shared sccache, the settlement quarantine and files outside RSI";

#[must_use]
pub fn owner_target_covering(owner_target_bytes: Option<u64>, short: u64) -> Option<u64> {
    owner_target_bytes.filter(|&bytes| short > 0 && bytes >= short)
}

#[must_use]
pub fn owner_clean_target_phrase(owner_target_bytes: u64) -> String {
    format!(
        "`scripts/clean-target` in the job owner's own sandbox, whose live target holds {} that no reclaim pass takes",
        bytes_phrase(owner_target_bytes)
    )
}

/// One persisting disk-floor hold of one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskHoldReport {
    pub job_id: Uuid,
    pub owner_session_id: Uuid,
    /// When the floor first held this wait (identity of the hold).
    pub held_since: DateTime<Utc>,
    /// Whole seconds the hold had lasted when the notice was cut.
    pub held_secs: u64,
    pub free_bytes: u64,
    pub floor_bytes: u64,
    /// Every target the reclaim pass can take now, over all its lanes (#1117).
    pub reclaimable_candidates: u32,
    /// #1117: the same count by lane, when read; `None` from an older writer.
    pub reclaim: Option<JobHoldReclaimV1>,
    /// #4046: free minus the running builds' reservations minus this job's
    /// requested growth, the figure the governor holds on.
    pub projected_free_bytes: u64,
    pub requested_growth_bytes: u64,
    /// Total reserved by the running builds.
    pub reserved_bytes: u64,
    pub reservation_count: u32,
    /// The largest reservation holders (bounded by the caller).
    pub reservations: Vec<JobHoldReservationV1>,
    pub owner_target_bytes: Option<u64>,
    // #1148: nothing running or reclaimable can clear the hold; the job is failed now.
    pub unsatisfiable: bool,
}

/// Where the notice went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskHoldRoute {
    /// New agent mail to the job owner.
    pub owner_mail: bool,
    /// New manager-inbox notice.
    pub manager_notice: bool,
}

impl DiskHoldRoute {
    /// Whether this pass wrote anything.
    #[must_use]
    pub fn any(self) -> bool {
        self.owner_mail || self.manager_notice
    }
}

impl DiskHoldReport {
    /// The identity of the hold the notice is deduplicated on.
    #[must_use]
    pub fn hold_key(&self) -> String {
        self.held_since.to_rfc3339_opts(SecondsFormat::Nanos, true)
    }

    pub fn subject(&self) -> String {
        format!("{DISK_HOLD_SUBJECT_PREFIX}{}", self.job_id)
    }

    /// The typed record the manager notice carries. #4475: a hold the manager
    /// cannot act on is stamped `actionable: false`, so the notice is routine
    /// (readable in the inbox, riding the next real wake) instead of a wake
    /// of its own per held job.
    #[must_use]
    pub fn state(&self) -> Value {
        let actionable = self.manager_actionable();
        let mut state = json!({
            "record_kind": DISK_HOLD_NOTICE,
            "actionable": actionable,
            "job_id": self.job_id,
            "owner_session_id": self.owner_session_id,
            "held_since": self.hold_key(),
            "held_secs": self.held_secs,
            "free_bytes": self.free_bytes,
            "floor_bytes": self.floor_bytes,
            "reclaimable_candidates": self.reclaimable_candidates,
            "reclaim": self.reclaim,
            "projected_free_bytes": self.projected_free_bytes,
            "requested_growth_bytes": self.requested_growth_bytes,
            "reserved_bytes": self.reserved_bytes,
            "reservation_count": self.reservation_count,
            "reservations": self.reservations,
            "needed_bytes": self.needed_bytes(),
            "needed_shortfall_bytes": self.needed_shortfall_bytes(),
            "owner_target_bytes": self.owner_target_bytes,
            "unsatisfiable": self.unsatisfiable,
            "detail": self.detail(),
        });
        if !actionable {
            state["routine_reason"] = json!(if self.explained_by_reservations() {
                "running builds' reservations explain the hold; it clears as they finish"
            } else {
                "the build-cache reclaim pass has eligible targets (one of its lanes) and frees space itself"
            });
        }
        state
    }

    // #1009: free space would admit the job (floor plus its own growth) were every reservation to end.
    #[must_use]
    pub fn explained_by_reservations(&self) -> bool {
        self.reserved_bytes > 0
            && self.free_bytes >= self.floor_bytes.saturating_add(self.requested_growth_bytes)
    }

    /// #4475: whether the manager can do anything about this hold. Only a
    /// real shortage with nothing for the reclaim sweep to take needs a hand
    /// (free space or cancel). A hold the running builds' reservations explain
    /// clears as they finish, and eligible reclaim targets are freed by the
    /// sweep itself; the job keeps its own wake either way.
    #[must_use]
    pub fn manager_actionable(&self) -> bool {
        !self.explained_by_reservations() && self.reclaimable_candidates == 0
    }

    /// #4518: how far the projected free space falls short of the floor.
    #[must_use]
    pub fn shortfall_bytes(&self) -> u64 {
        self.floor_bytes.saturating_sub(self.projected_free_bytes)
    }

    /// #491, #1077: the free space the job needs to start: the floor, the
    /// running builds' reserved growth and its own requested growth.
    #[must_use]
    pub fn needed_bytes(&self) -> u64 {
        self.floor_bytes
            .saturating_add(self.reserved_bytes)
            .saturating_add(self.requested_growth_bytes)
    }

    /// How far free space is from [`Self::needed_bytes`]. Unlike
    /// [`Self::shortfall_bytes`] it does not stop at the floor when the
    /// projection went negative (a projected figure is reported as 0).
    #[must_use]
    pub fn needed_shortfall_bytes(&self) -> u64 {
        self.needed_bytes().saturating_sub(self.free_bytes)
    }

    /// The sentence naming free against needed space, with the exact bytes when
    /// the shortfall is small.
    fn needs_sentence(&self) -> String {
        let short = self.needed_shortfall_bytes();
        if short == 0 {
            return String::new();
        }
        // A hold the running builds' reservations explain clears as they end:
        // the notice never tells the manager to free space by hand then.
        let advice = if self.explained_by_reservations() {
            String::new()
        } else {
            format!(
                ": freeing that much, from {}, admits it",
                self.free_source(short)
            )
        };
        let exact = if short < SMALL_SHORTFALL_BYTES {
            format!(
                " (exactly {} bytes needed, {} bytes free, {short} bytes = {} short{advice})",
                self.needed_bytes(),
                self.free_bytes,
                bytes_phrase(short)
            )
        } else {
            String::new()
        };
        let gib = |bytes: u64| bytes as f64 / 1_073_741_824.0;
        format!(
            " It needs {:.1} GiB free to start ({:.1} floor + {:.1} reserved + {:.1} its own requested growth) and has {:.1}, {:.1} GiB short{exact}.",
            gib(self.needed_bytes()),
            gib(self.floor_bytes),
            gib(self.reserved_bytes),
            gib(self.requested_growth_bytes),
            gib(self.free_bytes),
            gib(short),
        )
    }

    fn free_source(&self, short: u64) -> String {
        owner_target_covering(self.owner_target_bytes, short).map_or_else(
            || {
                "one finished sandbox's target with `scripts/clean-target` or the daemon's reclaim pass"
                    .to_owned()
            },
            owner_clean_target_phrase,
        )
    }

    fn by_hand(&self) -> String {
        let short = self.needed_shortfall_bytes();
        if let Some(own) = owner_target_covering(self.owner_target_bytes, short) {
            return format!(
                "the build-cache reclaim pass has no eligible target in any lane it can read, so free space by hand: {} covers the {} short",
                owner_clean_target_phrase(own),
                bytes_phrase(short)
            );
        }
        format!(
            "the build-cache reclaim pass has no eligible target in any lane it can read and the used space sits outside every lane it takes ({OUTSIDE_RECLAIM_LANES}), so free space by hand (`scripts/clean-target` on a finished sandbox)"
        )
    }

    fn outcome(&self) -> String {
        let explained = self.explained_by_reservations();
        let next = if explained {
            "the free space is above the floor and the running builds' reserved growth explains \
             the hold, so wait for the running builds to finish; do not free space by hand"
                .to_owned()
        } else if self.reclaimable_candidates == 0 {
            self.by_hand()
        } else {
            "the build-cache reclaim pass has eligible targets; free space or let it run".to_owned()
        };
        if self.unsatisfiable {
            return format!(
                "Nothing running or reclaimable can clear it, so the daemon fails the job now \
                 (job_admission_timed_out, class infrastructure_admission_timeout) instead of at \
                 the end of its admission allowance; {next} before its owner resubmits it"
            );
        }
        let cancel = if !explained && self.reclaimable_candidates == 0 {
            " or cancel the job"
        } else {
            ""
        };
        format!(
            "The floor and the job's admitted timeout are unchanged and the job compiles nothing \
             until the projection clears; {next}{cancel}"
        )
    }

    /// The notice text: the numbers and what to do, nothing periodic.
    #[must_use]
    pub fn detail(&self) -> String {
        let gib = |bytes: u64| bytes as f64 / 1_073_741_824.0;
        let growth = if self.requested_growth_bytes > 0 {
            format!(
                ", {:.1} GiB requested by this job",
                gib(self.requested_growth_bytes)
            )
        } else {
            String::new()
        };
        let holders = if self.reservations.is_empty() {
            String::new()
        } else {
            let named: Vec<String> = self
                .reservations
                .iter()
                .map(|holder| {
                    let who = holder.job_id.map_or_else(
                        || {
                            holder
                                .label
                                .clone()
                                .unwrap_or_else(|| "cargo unit".to_owned())
                        },
                        |id| id.to_string(),
                    );
                    format!("{who} {:.1} GiB", gib(holder.remaining_bytes))
                })
                .collect();
            let more = (self.reservation_count as usize).saturating_sub(named.len());
            let more = if more > 0 {
                format!(", +{more} more")
            } else {
                String::new()
            };
            format!(" Reservations: {}{more}.", named.join(", "))
        };
        format!(
            "[rsi daemon, #644 disk_floor_hold] Job {job} has been held by the host disk floor \
             for {mins} min (since {since}): projected free {projected:.1} GiB ({short:.1} GiB short of \
             the {floor:.1} GiB floor); {free:.1} GiB free, {reserved:.1} GiB reserved by {count} running \
             builds{growth} ({free_bytes} free bytes, {floor_bytes} floor bytes); {candidates} reclaimable \
             build-cache candidate(s){lanes}.{holders}{needs} {outcome}. This is the only notice for \
             this hold. Live state: AgentGetJob {job} (`hold`).",
            needs = self.needs_sentence(),
            outcome = self.outcome(),
            job = self.job_id,
            mins = self.held_secs / 60,
            since = self.hold_key(),
            projected = gib(self.projected_free_bytes),
            short = gib(self.shortfall_bytes()),
            free = gib(self.free_bytes),
            reserved = gib(self.reserved_bytes),
            count = self.reservation_count,
            free_bytes = self.free_bytes,
            floor = gib(self.floor_bytes),
            floor_bytes = self.floor_bytes,
            candidates = self.reclaimable_candidates,
            lanes = self
                .reclaim
                .as_ref()
                .map_or_else(String::new, |reclaim| format!(" ({})", reclaim.phrase())),
        )
    }
}

/// Subject prefix of a held launch's manager notice:
/// `disk_floor_hold:launch:<operation>`. It starts with
/// [`DISK_HOLD_SUBJECT_PREFIX`], so the project-wide notice scope already
/// admits it.
pub const LAUNCH_HOLD_SUBJECT_PREFIX: &str = "disk_floor_hold:launch:";

/// One persisting disk or sandbox free-space hold of one queued launch
/// (#720): a `create_session` (or `continue_from` continuation) the host
/// admission or the sandbox allocator keeps queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchHoldReport {
    pub filesystem: String,
    pub operation_id: Uuid,
    pub project_id: Uuid,
    /// When the hold was first observed (identity of the hold).
    pub held_since: DateTime<Utc>,
    /// Whole seconds the hold had lasted when the notice was cut.
    pub held_secs: u64,
    /// `disk_pressure` or `sandbox_free_space`.
    pub reason: String,
    pub free_bytes: u64,
    /// Free bytes the launch needs: the floor, plus the worker build reserve
    /// for `disk_pressure`.
    pub needed_bytes: u64,
}

impl LaunchHoldReport {
    /// The identity of the hold the notice is deduplicated on.
    #[must_use]
    pub fn hold_key(&self) -> String {
        self.held_since.to_rfc3339_opts(SecondsFormat::Nanos, true)
    }

    pub fn subject(&self) -> String {
        format!("{LAUNCH_HOLD_SUBJECT_PREFIX}{}", self.operation_id)
    }

    /// The typed record the manager notice carries.
    #[must_use]
    pub fn state(&self) -> Value {
        let mut state = json!({
            "record_kind": DISK_HOLD_NOTICE,
            "operation_id": self.operation_id,
            "held_since": self.hold_key(),
            "held_secs": self.held_secs,
            "reason": self.reason,
            "free_bytes": self.free_bytes,
            "needed_bytes": self.needed_bytes,
            "detail": self.detail(),
        });
        if !self.filesystem.is_empty() {
            state["filesystem"] = json!(self.filesystem);
        }
        state
    }

    /// The notice text: the numbers and what to do, nothing periodic.
    #[must_use]
    pub fn detail(&self) -> String {
        let gib = |bytes: u64| bytes as f64 / 1_073_741_824.0;
        let filesystem = if self.filesystem.is_empty() {
            String::new()
        } else {
            format!("; filesystem={}", self.filesystem)
        };

        format!(
            "[rsi daemon, #720 disk_floor_hold] Queued launch {op} has been held by {reason} \
             for {mins} min (since {since}): {free:.1} GiB free, {needed:.1} GiB needed \
             ({free_bytes} free bytes, {needed_bytes} needed bytes{filesystem}). The launch stays queued \
             and starts on its own once the space returns; free space by hand \
             (`scripts/clean-target` on a finished sandbox) or cancel the launch. This is the \
             only notice for this hold. Live state: AgentManagerGetAction {op} (`held`).",
            op = self.operation_id,
            filesystem = filesystem,
            reason = self.reason,
            mins = self.held_secs / 60,
            since = self.hold_key(),
            free = gib(self.free_bytes),
            needed = gib(self.needed_bytes),
            free_bytes = self.free_bytes,
            needed_bytes = self.needed_bytes,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_holds_keep_their_numbers_and_routine_notice_contract() {
        let report = DiskHoldReport {
            job_id: Uuid::from_u128(1),
            owner_session_id: Uuid::from_u128(2),
            held_since: Utc::now(),
            held_secs: 180,
            free_bytes: 120 << 30,
            floor_bytes: 100 << 30,
            reclaimable_candidates: 0,
            projected_free_bytes: 90 << 30,
            requested_growth_bytes: 10 << 30,
            reserved_bytes: 20 << 30,
            reservation_count: 1,
            reservations: vec![],
            reclaim: None,
            owner_target_bytes: None,
            unsatisfiable: false,
        };
        let state = report.state();
        assert_eq!(state["actionable"], false);
        assert_eq!(state["reserved_bytes"], 20_u64 << 30);
        assert!(
            state["routine_reason"]
                .as_str()
                .unwrap()
                .contains("reservations")
        );
        assert_eq!(report.shortfall_bytes(), 10 << 30);
        assert_eq!(
            report.subject(),
            format!("disk_floor_hold:{}", report.job_id)
        );
        assert!(report.detail().contains("wait for the running builds"));
    }

    fn report_with(
        free: u64,
        floor: u64,
        reserved: u64,
        requested: u64,
        candidates: u32,
    ) -> DiskHoldReport {
        DiskHoldReport {
            job_id: Uuid::from_u128(1),
            owner_session_id: Uuid::from_u128(2),
            held_since: Utc::now(),
            held_secs: 3600,
            free_bytes: free,
            floor_bytes: floor,
            reclaimable_candidates: candidates,
            projected_free_bytes: free.saturating_sub(reserved + requested),
            requested_growth_bytes: requested,
            reserved_bytes: reserved,
            reservation_count: u32::from(reserved > 0),
            reservations: vec![],
            reclaim: None,
            owner_target_bytes: None,
            unsatisfiable: false,
        }
    }

    /// #1117: the notice counted terminal sandbox rows only, so a hold the pass
    /// could still serve through a stray, pool, scratch or shared-cache target
    /// read "no eligible target, free space by hand" and woke the manager. The
    /// count is every lane's, the text names the lanes, and a hold none of them
    /// can serve says so and still needs a hand.
    #[test]
    fn the_count_and_text_cover_every_lane_the_pass_takes_1117() {
        use crate::agent_jobs::JobHoldReclaimV1;
        let stray_only = JobHoldReclaimV1 {
            lanes_measured: true,
            preview_age_secs: Some(12),
            stray_targets: 2,
            lane_bytes: 6 << 30,
            ..JobHoldReclaimV1::default()
        };
        assert_eq!(stray_only.total(), 2);
        let mut held = report_with(17 << 30, 10 << 30, 0, 14 << 30, stray_only.total());
        held.reclaim = Some(stray_only);
        // A terminal-only count would have been 0 here: the hold is routine.
        assert!(!held.manager_actionable());
        let detail = held.detail();
        for needle in [
            "2 reclaimable build-cache candidate(s) (0 terminal sandbox, 2 stray, 0 pool/warm-slot, 0 scratch and 0 shared-cache target(s), 6.0 GiB outside the terminal lane)",
            "the build-cache reclaim pass has eligible targets",
        ] {
            assert!(detail.contains(needle), "{needle} missing: {detail}");
        }
        assert!(!detail.contains("no eligible target"), "{detail}");
        assert_eq!(held.state()["reclaim"]["stray_targets"], 2);

        // Every lane measured and nothing in any: only then is it a hand.
        let none = JobHoldReclaimV1 {
            lanes_measured: true,
            preview_age_secs: Some(3),
            live_bytes: 25 << 30,
            ..JobHoldReclaimV1::default()
        };
        let mut stuck = report_with(17 << 30, 10 << 30, 0, 14 << 30, none.total());
        stuck.reclaim = Some(none);
        assert!(stuck.manager_actionable());
        let detail = stuck.detail();
        for needle in [
            "no eligible target in any lane it can read",
            "25.0 GiB more sits in live consumers' build targets, which the pass never takes",
        ] {
            assert!(detail.contains(needle), "{needle} missing: {detail}");
        }

        // No preview yet: the other lanes read unmeasured, never empty.
        let unmeasured = JobHoldReclaimV1::default();
        assert!(
            unmeasured.phrase().contains("no preview yet"),
            "{}",
            unmeasured.phrase()
        );
    }

    /// #491, #1077: six scoped tests waited an hour at 36.1 GB free against a
    /// need of 36.28 GB and the notice never said so. It now names the need,
    /// the free space and the shortfall, in exact bytes when small.
    #[test]
    fn the_notice_names_free_against_needed_bytes_and_the_exact_small_shortfall_491() {
        let near = report_with(36_100_000_000, 10_737_418_240, 0, 25_540_000_000, 0);
        assert_eq!(near.needed_bytes(), 36_277_418_240);
        assert_eq!(near.needed_shortfall_bytes(), 177_418_240);
        let detail = near.detail();
        for needle in [
            "It needs 33.8 GiB free to start (10.0 floor + 0.0 reserved + 23.8 its own requested growth) and has 33.6, 0.2 GiB short",
            "(exactly 36277418240 bytes needed, 36100000000 bytes free, 177418240 bytes = 169 MiB short: freeing that much",
            "`scripts/clean-target`",
            // The #4518 projection line is unchanged.
            "projected free 9.8 GiB (0.2 GiB short of the 10.0 GiB floor)",
        ] {
            assert!(detail.contains(needle), "{needle} missing: {detail}");
        }
        let state = near.state();
        assert_eq!(state["needed_bytes"], 36_277_418_240_u64);
        assert_eq!(state["needed_shortfall_bytes"], 177_418_240_u64);
    }

    #[test]
    fn a_hold_its_own_growth_causes_is_not_explained_by_a_reservation_1009() {
        let own_growth = report_with(26 << 30, 10 << 30, 4 << 30, 23 << 30, 0);
        assert!(!own_growth.explained_by_reservations());
        assert!(own_growth.manager_actionable());
        assert_eq!(own_growth.state()["actionable"], true);

        let behind_holder = report_with(40 << 30, 10 << 30, 4 << 30, 23 << 30, 0);
        assert!(behind_holder.explained_by_reservations());
        assert!(!behind_holder.manager_actionable());
    }

    /// A large shortfall keeps plain figures, a hold the reservations explain
    /// is never told to free space by hand, and a job that fits says nothing.
    #[test]
    fn a_large_or_explained_or_fitting_hold_has_no_exact_bytes_or_hand_advice_491() {
        let far = report_with(17 << 30, 10 << 30, 0, 14 << 30, 0);
        let detail = far.detail();
        assert!(
            detail.contains("It needs 24.0 GiB free to start"),
            "{detail}"
        );
        assert!(detail.contains("7.0 GiB short."), "{detail}");
        assert!(!detail.contains("exactly"), "{detail}");

        let explained = report_with(40 << 30, 30 << 30, 10 << 30, 1 << 30, 0);
        assert!(explained.explained_by_reservations());
        let detail = explained.detail();
        assert!(
            detail.contains("(exactly 44023414784 bytes needed"),
            "{detail}"
        );
        assert!(!detail.contains("scripts/clean-target"), "{detail}");
        assert!(detail.contains("do not free space by hand"), "{detail}");

        let fits = report_with(50 << 30, 10 << 30, 0, 14 << 30, 0);
        assert_eq!(fits.needed_shortfall_bytes(), 0);
        assert!(!fits.detail().contains("It needs"), "{}", fits.detail());
        assert_eq!(bytes_phrase(0), "0 MiB");
        assert_eq!(bytes_phrase(3 << 29), "1.5 GiB");
    }

    #[test]
    fn an_unsatisfiable_notice_names_the_owner_target_or_where_the_space_is_1148() {
        let short = 75_240_244;
        let mut held = report_with(32_356_253_696, 10 << 30, 0, 32_431_493_940 - (10 << 30), 0);
        assert_eq!(held.needed_shortfall_bytes(), short);
        held.unsatisfiable = true;
        held.owner_target_bytes = Some(365 << 20);
        assert!(held.manager_actionable());
        let detail = held.detail();
        for needle in [
            "the daemon fails the job now (job_admission_timed_out, class infrastructure_admission_timeout)",
            "`scripts/clean-target` in the job owner's own sandbox, whose live target holds 365 MiB",
            "covers the 72 MiB short",
            "75240244 bytes = 72 MiB short: freeing that much, from `scripts/clean-target` in the job owner's own sandbox",
            "before its owner resubmits it",
        ] {
            assert!(detail.contains(needle), "{needle} missing: {detail}");
        }
        assert_eq!(held.state()["unsatisfiable"], true);
        assert_eq!(held.state()["owner_target_bytes"], 365_u64 << 20);
        assert_eq!(held.state()["needed_shortfall_bytes"], short);

        held.owner_target_bytes = Some(short - 1);
        let detail = held.detail();
        for needle in [
            OUTSIDE_RECLAIM_LANES,
            "free space by hand (`scripts/clean-target` on a finished sandbox)",
            "one finished sandbox's target with `scripts/clean-target`",
        ] {
            assert!(detail.contains(needle), "{needle} missing: {detail}");
        }

        held.unsatisfiable = false;
        assert!(
            held.detail().contains(
                "until the projection clears; the build-cache reclaim pass has no eligible target"
            ),
            "{}",
            held.detail()
        );
        assert!(
            held.detail().contains("or cancel the job"),
            "{}",
            held.detail()
        );
    }
}
