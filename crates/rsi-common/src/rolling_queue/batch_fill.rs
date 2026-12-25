use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
    QueueFiltersState, ROLLING_QUEUE_DEFAULT_FILTER_BUDGET, RollingQueueEntryV1, RollingQueueGate,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueFillStop {
    Size,
    OtherProject,
    ProbeHold,
    Budget,
    SoloGate,
    UnknownFootprint,
    LaneOverlap,
    DocsTurn,
    WindowEnd,
}

/// The packages a queued source changes plus their reverse dependencies:
/// `Some(set)` when the daemon could resolve them, `None` when the source
/// touches (or may touch) the whole workspace or could not be read. A batch
/// is only ever claimed beside a gating batch when both sets are `Some` and
/// disjoint (#1224).
pub type LanePackages = Option<BTreeSet<String>>;

pub struct LaneFootprint {
    pub packages: LanePackages,
    pub paths: Vec<String>,
}

static FILTER_BUDGET: AtomicUsize = AtomicUsize::new(ROLLING_QUEUE_DEFAULT_FILTER_BUDGET as usize);

/// #8353: the live filter budget (setting `rolling_queue_filter_budget`); the head entry is always admitted.
pub fn rolling_queue_filter_budget() -> usize {
    FILTER_BUDGET.load(Ordering::Relaxed)
}

pub fn set_rolling_queue_filter_budget(budget: usize) {
    FILTER_BUDGET.store(budget, Ordering::Relaxed);
}

/// #4007: a fix-claiming entry shares a gate only with members of at most this many filters.
pub const ROLLING_QUEUE_PRIORITY_COMPANION_FILTERS: usize = 600;

/// #4007 (review #4027): how many filters an entry weighs against the batch
/// budget. Normally its filter count. An entry whose derivation went over
/// budget (`lander_selects`) and that carries no filters of its own is
/// unbounded: the lander selects its tests itself, and `union_filters` gives a
/// Rust-touching member with no filters a full affected gate for the whole
/// batch. It counts as infinitely wide, so it gates alone and nothing (an
/// expedited fix above all) is batched with it. A docs-only entry in that
/// state is treated the same: the store holds no diff, so it cannot tell, and
/// gating alone is the safe side.
///
/// #4452 S5 (D10): a `generic_cargo` entry is unbounded too. The generic
/// lander gate takes exactly one source, so it gates alone.
pub fn batch_width(entry: &RollingQueueEntryV1) -> usize {
    if entry.migration_version.is_some()
        || entry.gate == RollingQueueGate::GenericCargo
        || (entry.filters_state == Some(QueueFiltersState::LanderSelects)
            && entry.test_filters.is_empty())
    {
        usize::MAX
    } else {
        entry.test_filters.len()
    }
}

pub fn fill_stop(
    members: &[RollingQueueEntryV1],
    max: usize,
    ended: Option<QueueFillStop>,
) -> QueueFillStop {
    if members.len() == max {
        QueueFillStop::Size
    } else if members
        .first()
        .is_some_and(|head| batch_width(head) == usize::MAX)
    {
        QueueFillStop::SoloGate
    } else {
        ended.unwrap_or(QueueFillStop::WindowEnd)
    }
}

pub fn batch_admits(members: &[RollingQueueEntryV1], next: &RollingQueueEntryV1) -> bool {
    let entries = members.iter().chain([next]);
    let total = entries
        .clone()
        .fold(0usize, |sum, entry| sum.saturating_add(batch_width(entry)));
    let fix_claim = entries.clone().any(|entry| !entry.fixes_tests.is_empty());
    total <= rolling_queue_filter_budget()
        && (!fix_claim
            || entries
                .map(batch_width)
                .all(|width| width <= ROLLING_QUEUE_PRIORITY_COMPANION_FILTERS))
}

#[cfg(test)]
mod tests {
    use super::super::{RollingQueueBinding, RollingQueueEntryState};
    use super::*;

    fn entry(width: usize) -> RollingQueueEntryV1 {
        RollingQueueEntryV1 {
            issue: None,
            claim: None,
            id: uuid::Uuid::from_u128(1),
            sequence: 1,
            source_commit: "b".repeat(40),
            source_session_id: uuid::Uuid::from_u128(2),
            owner_epic_id: None,
            binding: RollingQueueBinding::Unbound,
            work_key: None,
            migration_version: None,
            hot_files: Vec::new(),
            test_filters: vec!["rsi=one".into(); width],
            derived_test_filters: Vec::new(),
            filter_derivation_requested: false,
            fixes_tests: Vec::new(),
            filters_state: None,
            provisional_proof: None,
            expedite_reason: None,
            unverified_reason: None,
            new_failures_judged: false,
            attested_by: None,
            gate: RollingQueueGate::Rsi,
            cargo_selection: None,
            state: RollingQueueEntryState::Queued,
            outcome: None,
            enqueued_at: "2026-10-27T00:00:00.000000000Z".into(),
            finished_at: None,
        }
    }

    #[test]
    fn an_entry_weighs_its_filters_unless_it_gates_alone_7728() {
        let mut migration = entry(3);
        migration.migration_version = Some(900);
        let mut generic = entry(3);
        generic.gate = RollingQueueGate::GenericCargo;
        let mut unfiltered = entry(0);
        unfiltered.filters_state = Some(QueueFiltersState::LanderSelects);
        let mut named = entry(3);
        named.filters_state = Some(QueueFiltersState::LanderSelects);
        assert_eq!(
            [&entry(3), &migration, &generic, &unfiltered, &named].map(batch_width),
            [3, usize::MAX, usize::MAX, usize::MAX, 3]
        );
    }

    #[test]
    fn a_batch_admits_up_to_the_budget_and_a_fix_claim_only_small_companions_7728() {
        let head = [entry(rolling_queue_filter_budget() - 10)];
        assert!(batch_admits(&head, &entry(10)));
        assert!(!batch_admits(&head, &entry(11)));

        let mut fix = entry(1);
        fix.fixes_tests = vec!["x::y".into()];
        let small = [entry(ROLLING_QUEUE_PRIORITY_COMPANION_FILTERS)];
        let wide = [entry(ROLLING_QUEUE_PRIORITY_COMPANION_FILTERS + 1)];
        assert!(batch_admits(&small, &fix));
        assert!(!batch_admits(&wide, &fix));
    }
}
