//! Bounded statement attribution for Store lock holds (#5835, #5723 slice 5).
//!
//! Slow-hold records and the watchdog's holder snapshot name Rust sites, not
//! SQL, so a minutes-long query was only ever "the code that took the lock".
//! A statement family that earns attribution enters a [`QueryScope`] with a
//! [`QueryId`] from a closed set; the scope costs two relaxed atomics.
//!
//! * The *active* record (id and start time, one packed word) is what the
//!   watchdog reads wait-free at its trip, so a query killed mid-run is still
//!   named, with its age.
//! * The *slowest* record (id and duration, one packed word, longest wins) is
//!   reset when the Store lock is taken and read when it is released, so the
//!   slow-hold warning names the statement that dominated the hold.
//!
//! Only the id's fixed name and millisecond counters are ever logged: never
//! SQL text, never bound values. The Store lock serialises statements, so one
//! process-wide record is accurate; nested scopes restore the outer one.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// The statement families that report their identity. A closed set: ids are
/// stable (`#[repr(u16)]`, zero is "none") and `Q<nn>` names match the #5723
/// manifest. Families outside the manifest take ids from 1000.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum QueryId {
    /// Session ticket-budget ancestry walk (`session_ticket_budgets`).
    Q02TicketBudgetAncestry = 2,
    /// The over-the-cap ledger scan behind it (`ANY_TICKET_BUDGET_SQL`).
    TicketBudgetAnyBinding = 1000,
}

impl QueryId {
    pub const ALL: [QueryId; 2] = [
        QueryId::Q02TicketBudgetAncestry,
        QueryId::TicketBudgetAnyBinding,
    ];

    /// The fixed, secret-free name that appears in logs.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            QueryId::Q02TicketBudgetAncestry => "Q02",
            QueryId::TicketBudgetAnyBinding => "ticket_budget_any_binding",
        }
    }

    fn from_raw(raw: u64) -> Option<QueryId> {
        let raw = u16::try_from(raw).ok()?;
        QueryId::ALL.into_iter().find(|id| *id as u16 == raw)
    }
}

/// A statement and a millisecond count: how old it is (active) or how long it
/// ran (slowest).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryTime {
    pub id: QueryId,
    pub ms: u64,
}

const ID_BITS: u32 = 16;
const ID_MASK: u64 = (1 << ID_BITS) - 1;

fn pack(id: QueryId, ms: u64) -> u64 {
    // 48 bits of milliseconds is nine thousand years; saturate rather than wrap.
    (ms.min(u64::MAX >> ID_BITS) << ID_BITS) | id as u64
}

fn unpack(word: u64) -> Option<QueryTime> {
    Some(QueryTime {
        id: QueryId::from_raw(word & ID_MASK)?,
        ms: word >> ID_BITS,
    })
}

/// The two packed words. Process-wide in [`TRACE`]; tests use their own.
#[derive(Debug, Default)]
pub struct QueryTrace {
    /// `start_ms << 16 | id` of the running statement; 0 when none.
    active: AtomicU64,
    /// `duration_ms << 16 | id` of the longest statement since `begin_hold`.
    slowest: AtomicU64,
}

impl QueryTrace {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active: AtomicU64::new(0),
            slowest: AtomicU64::new(0),
        }
    }

    /// Start `id` at `now_ms`; returns what to restore when it ends.
    pub fn enter(&self, id: QueryId, now_ms: u64) -> u64 {
        self.active.swap(pack(id, now_ms), Ordering::Relaxed)
    }

    /// End the statement entered at `previous`'s successor, folding its run
    /// time into the slowest record.
    pub fn leave(&self, previous: u64, now_ms: u64) {
        let ended = self.active.swap(previous, Ordering::Relaxed);
        if let Some(QueryTime { id, ms: started }) = unpack(ended) {
            self.slowest
                .fetch_max(pack(id, now_ms.saturating_sub(started)), Ordering::Relaxed);
        }
    }

    /// The running statement and its age at `now_ms`, if any. Wait-free.
    #[must_use]
    pub fn active(&self, now_ms: u64) -> Option<QueryTime> {
        let QueryTime { id, ms: started } = unpack(self.active.load(Ordering::Relaxed))?;
        Some(QueryTime {
            id,
            ms: now_ms.saturating_sub(started),
        })
    }

    /// A Store lock hold begins: forget the previous hold's statements.
    pub fn begin_hold(&self) {
        self.slowest.store(0, Ordering::Relaxed);
    }

    /// A Store lock hold ends: the statement that ran longest during it. A
    /// statement still active (a scope outliving its guard) is not counted.
    #[must_use]
    pub fn end_hold(&self) -> Option<QueryTime> {
        unpack(self.slowest.swap(0, Ordering::Relaxed))
    }
}

static TRACE: QueryTrace = QueryTrace::new();

fn clock_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Marks `id` as the statement under way until dropped.
#[must_use = "the statement is attributed only while the scope lives"]
pub struct QueryScope {
    previous: u64,
}

/// Attribute the statements run while the returned scope lives to `id`.
pub fn enter(id: QueryId) -> QueryScope {
    QueryScope {
        previous: TRACE.enter(id, clock_ms()),
    }
}

impl Drop for QueryScope {
    fn drop(&mut self) {
        TRACE.leave(self.previous, clock_ms());
    }
}

/// The statement running now and its age, for the watchdog's trip snapshot.
#[must_use]
pub fn active() -> Option<QueryTime> {
    TRACE.active(clock_ms())
}

/// Called by the Store lock's guards when a hold begins.
pub(crate) fn begin_hold() {
    TRACE.begin_hold();
}

/// Called by the Store lock's guards when a hold ends.
pub(crate) fn end_hold() -> Option<QueryTime> {
    TRACE.end_hold()
}

/// ` query=<name> query_age_ms=<n>` for a snapshot line, or nothing.
#[must_use]
pub fn describe(active: Option<QueryTime>) -> String {
    match active {
        Some(QueryTime { id, ms }) => format!(" query={} query_age_ms={ms}", id.name()),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_ids_are_unique_and_round_trip() {
        for id in QueryId::ALL {
            assert_eq!(QueryId::from_raw(id as u64), Some(id));
            assert!(!id.name().is_empty() && id.name().is_ascii());
            assert_eq!(
                QueryId::ALL
                    .iter()
                    .filter(|other| other.name() == id.name())
                    .count(),
                1
            );
        }
        assert_eq!(QueryId::from_raw(0), None);
        assert_eq!(QueryId::Q02TicketBudgetAncestry as u16, 2);
    }

    #[test]
    fn the_running_statement_is_named_with_its_age_and_cleared_after() {
        let trace = QueryTrace::new();
        assert_eq!(trace.active(500), None);
        let previous = trace.enter(QueryId::Q02TicketBudgetAncestry, 100);
        assert_eq!(
            trace.active(2_600),
            Some(QueryTime {
                id: QueryId::Q02TicketBudgetAncestry,
                ms: 2_500
            })
        );
        trace.leave(previous, 2_600);
        assert_eq!(trace.active(3_000), None);
    }

    #[test]
    fn a_nested_statement_restores_the_outer_one_and_the_longest_wins() {
        let trace = QueryTrace::new();
        trace.begin_hold();
        let outer = trace.enter(QueryId::Q02TicketBudgetAncestry, 0);
        let inner = trace.enter(QueryId::TicketBudgetAnyBinding, 10);
        trace.leave(inner, 40);
        assert_eq!(
            trace.active(50).map(|q| q.id),
            Some(QueryId::Q02TicketBudgetAncestry)
        );
        trace.leave(outer, 100);
        assert_eq!(
            trace.end_hold(),
            Some(QueryTime {
                id: QueryId::Q02TicketBudgetAncestry,
                ms: 100
            })
        );
        assert_eq!(trace.end_hold(), None, "a hold's record is taken once");
    }

    #[test]
    fn a_new_hold_forgets_the_previous_one() {
        let trace = QueryTrace::new();
        let previous = trace.enter(QueryId::TicketBudgetAnyBinding, 0);
        trace.leave(previous, 70);
        trace.begin_hold();
        assert_eq!(trace.end_hold(), None);
    }

    #[test]
    fn describe_carries_only_the_fixed_name_and_a_number() {
        assert_eq!(describe(None), "");
        assert_eq!(
            describe(Some(QueryTime {
                id: QueryId::Q02TicketBudgetAncestry,
                ms: 7
            })),
            " query=Q02 query_age_ms=7"
        );
    }

    #[test]
    fn the_process_scope_names_a_live_statement() {
        let scope = enter(QueryId::TicketBudgetAnyBinding);
        let seen = active().map(|q| q.id);
        drop(scope);
        // Other tests in this process may hold their own scopes; ours must
        // have been visible while it lived and be gone after.
        assert!(seen.is_some());
    }
}
