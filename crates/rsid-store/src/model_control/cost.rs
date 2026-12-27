//! Per-invocation cost resolution (#584, #585).
//!
//! One rule decides `model_invocations.estimated_cost_usd` for every provider
//! path that settles through [`crate::model_control::call_control`]:
//!
//! 1. a **provider-reported** cost (for example OpenRouter `usage.cost`) is
//!    used verbatim;
//! 2. a loopback `Local` model costs a real `0.0`;
//! 3. otherwise the cost is **estimated** from token usage with a price from
//!    [`price_for_model`] (documented list prices only);
//! 4. a model with no known price stays `None` (NULL). A price is never
//!    invented.
//!
//! The session total (`sessions.cost_usd`) for these providers is the sum of
//! the session's settled invocation costs, so both columns always agree.

// #7799: a lifecycle row's tokens and wall time are its own; its cost is too only for a Claude CLI row created since 2026-11-06T19:20Z (#6137), else a session running total.
// #330: the whole-store window is only the test oracle for the session-scoped variants below.
// #7799: only running-total rows are differenced; a row outside the predecessor window counts its own value.
// #9667: a Harness row is one model request, so it is never differenced: two calls of equal cost are two costs.
#[cfg(any(test, feature = "test-seam"))]
macro_rules! cost_increment_sql {
    () => {
        "SELECT m.id AS invocation_id,
        CASE WHEN m.estimated_cost_usd IS NULL THEN NULL
             WHEN l.prev_cost IS NULL OR m.estimated_cost_usd < l.prev_cost THEN m.estimated_cost_usd
             ELSE m.estimated_cost_usd - l.prev_cost END AS cost_increment_usd
     FROM model_invocations m
     LEFT JOIN (
        SELECT id, LAG(estimated_cost_usd) OVER (
                   PARTITION BY session_id ORDER BY created_at, id) AS prev_cost
        FROM model_invocations
        WHERE admission_status = 'admitted' AND session_id IS NOT NULL
          AND estimated_cost_usd IS NOT NULL
          AND purpose IN ('session.launch.fresh', 'session.continue.resume', 'session.rotate.child')
          AND lower(provider) IS NOT 'harness'
          AND (lower(provider) IS NOT 'claude' OR created_at < '2026-11-06T19:20')
     ) l ON l.id = m.id"
    };
}

/// The whole-store increment table restricted to the invocations of one
/// session, `?1`.
/// The predecessor window is partitioned by session, so restricting its input
/// to whole sessions yields exactly the rows the unrestricted table holds for
/// them, without sorting every admitted invocation of the store first (#2939:
/// the full window cost ~0.2 s and a temp-file spill per manager pass on the
/// hub). The unary `+` keeps the planner on the session index: most admitted
/// rows carry those purposes. Zero-argument macros (not one with a parameter)
/// so the protected-DML source audit can expand them. The scoped tables also
/// carry each invocation's `session_id`, `admission_status`, provider and model
/// (billing classification, #3533), so a consumer
/// that groups by session reads them here instead of joining
/// `model_invocations` again per invocation (#3043: the manager pass's spend
/// ledger, bounded per member by #2494).
macro_rules! cost_increment_for_session_sql {
    () => {
        "SELECT m.id AS invocation_id, m.session_id AS session_id,
        m.admission_status AS admission_status,
        CASE WHEN m.estimated_cost_usd IS NULL THEN NULL
             WHEN l.prev_cost IS NULL OR m.estimated_cost_usd < l.prev_cost THEN m.estimated_cost_usd
             ELSE m.estimated_cost_usd - l.prev_cost END AS cost_increment_usd, m.provider AS provider, m.model AS model
     FROM model_invocations m
     LEFT JOIN (
        SELECT id, LAG(estimated_cost_usd) OVER (
                   PARTITION BY session_id ORDER BY created_at, id) AS prev_cost
        FROM model_invocations
        WHERE admission_status = 'admitted' AND session_id IN (?1)
          AND estimated_cost_usd IS NOT NULL
          AND +purpose IN ('session.launch.fresh', 'session.continue.resume', 'session.rotate.child')
          AND lower(provider) IS NOT 'harness'
          AND (lower(provider) IS NOT 'claude' OR created_at < '2026-11-06T19:20')
     ) l ON l.id = m.id
     WHERE m.session_id IN (?1)"
    };
}
pub(crate) use cost_increment_for_session_sql;

/// [`cost_increment_for_session_sql`] over the sessions of an `ids(id)` CTE the
/// embedding statement defines; the texts differ only in that set (a test
/// compares them).
#[macro_export]
macro_rules! cost_increment_for_ids_sql {
    () => {
        "SELECT m.id AS invocation_id, m.session_id AS session_id,
        m.admission_status AS admission_status,
        CASE WHEN m.estimated_cost_usd IS NULL THEN NULL
             WHEN l.prev_cost IS NULL OR m.estimated_cost_usd < l.prev_cost THEN m.estimated_cost_usd
             ELSE m.estimated_cost_usd - l.prev_cost END AS cost_increment_usd, m.provider AS provider, m.model AS model
     FROM model_invocations m
     LEFT JOIN (
        SELECT id, LAG(estimated_cost_usd) OVER (
                   PARTITION BY session_id ORDER BY created_at, id) AS prev_cost
        FROM model_invocations
        WHERE admission_status = 'admitted' AND session_id IN (SELECT id FROM ids)
          AND estimated_cost_usd IS NOT NULL
          AND +purpose IN ('session.launch.fresh', 'session.continue.resume', 'session.rotate.child')
          AND lower(provider) IS NOT 'harness'
          AND (lower(provider) IS NOT 'claude' OR created_at < '2026-11-06T19:20')
     ) l ON l.id = m.id
     WHERE m.session_id IN (SELECT id FROM ids)"
    };
}
pub(crate) use cost_increment_for_ids_sql;

/// The same SQL as a `&str` value, for tests and non-literal contexts.
#[cfg(any(test, feature = "test-seam"))]
pub const COST_INCREMENT_SQL: &str = cost_increment_sql!();

#[cfg(any(test, feature = "test-seam"))]
pub use rsid_config::model_control::cost::clear_discovered_prices;
pub(crate) use rsid_config::model_control::cost::resolve_invocation_cost;
pub use rsid_config::model_control::cost::{
    BEDROCK_REGIONAL_PREMIUM, CostResolution, DiscoveredPrice, ModelPrice, PriceBasis,
    PricingIdentity, PricingRoute, PricingSource, UnpricedReason, discovered_price,
    discovered_prices_fetched_at, is_claude_cli_provider, price_for_model, pricing_identity,
    publish_discovered_prices, resolve_cost, unpriced_reason_for_model,
};

#[cfg(test)]
mod tests {
    use super::*;

    use rsid_config::model_control::cost::SESSION_LIFECYCLE_PURPOSES;

    fn insert_invocation(
        store: &crate::store::Store,
        id: &str,
        purpose: &str,
        session: &str,
        cost: Option<f64>,
        minute: u32,
    ) {
        store
            .conn
            .execute(
                "INSERT INTO model_invocations(id, purpose, invocation_kind, foreground,
                                               paid_risk, admission_status, status, provider,
                                               model, trigger_source, session_id,
                                               estimated_cost_usd, created_at)
                 VALUES(?1, ?2, 'session_lifecycle', 'foreground', 'paid_capable', 'admitted',
                        'completed', 'Claude', 'claude-opus-test', 'test', ?3, ?4, ?5)",
                rusqlite::params![
                    id,
                    purpose,
                    session,
                    cost,
                    format!("2026-10-14T10:{minute:02}:00.000000000Z")
                ],
            )
            .unwrap();
    }

    // #7799: a row settled before the cutover holds the session's running total and counts its growth (#2593).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn session_launch_and_resume_costs_are_cumulative_and_read_as_increments() {
        let store = crate::store::Store::open_in_memory().expect("store");
        let a = "00000000-0000-0000-0000-00000000000a";
        let b = "00000000-0000-0000-0000-00000000000b";
        let launch = "session.launch.fresh";
        let resume = "session.continue.resume";
        // Session A: rising running totals, a restart (drop to 0.20), an
        // unpriced row that is nobody's predecessor, then more growth.
        insert_invocation(&store, "a1", launch, a, Some(0.61), 1);
        insert_invocation(&store, "a2", resume, a, Some(0.90), 2);
        insert_invocation(&store, "a3", resume, a, Some(0.93), 3);
        insert_invocation(&store, "a4", resume, a, Some(0.20), 4);
        insert_invocation(&store, "a5", resume, a, None, 5);
        insert_invocation(&store, "a6", resume, a, Some(0.50), 6);
        // A per-call purpose of the same session keeps its own cost.
        insert_invocation(&store, "a7", "session.turn", a, Some(2.0), 7);
        // Another session never differences against A.
        insert_invocation(&store, "b1", launch, b, Some(1.0), 2);
        insert_invocation(&store, "b2", resume, b, Some(1.5), 8);

        let mut stmt = store
            .conn
            .prepare(&format!(
                "SELECT invocation_id, cost_increment_usd FROM ({COST_INCREMENT_SQL})"
            ))
            .unwrap();
        let increments: std::collections::HashMap<String, Option<f64>> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(increments.len(), 9, "one row per invocation");
        let near = |id: &str, want: Option<f64>| match (increments[id], want) {
            (Some(got), Some(want)) => assert!((got - want).abs() < 1e-9, "{id}: {got}"),
            (got, want) => assert_eq!(got, want, "{id}"),
        };
        near("a1", Some(0.61));
        near("a2", Some(0.29));
        near("a3", Some(0.03));
        near("a4", Some(0.20));
        near("a5", None);
        near("a6", Some(0.30));
        near("a7", Some(2.0));
        near("b1", Some(1.0));
        near("b2", Some(0.5));

        // The raw column overstates; the session total sums the increments and
        // equals the last running total plus the independent per-call cost.
        let raw_a: f64 = store
            .conn
            .query_row(
                "SELECT SUM(estimated_cost_usd) FROM model_invocations WHERE session_id = ?1",
                [a],
                |row| row.get(0),
            )
            .unwrap();
        assert!((raw_a - 5.14).abs() < 1e-9, "{raw_a}");
        let total = store
            .session_model_invocation_cost_total(a.parse().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            (total - (0.61 + 0.29 + 0.03 + 0.20 + 0.30 + 2.0)).abs() < 1e-9,
            "{total}"
        );
    }

    /// #2939: the session-scoped derived table gives every invocation of the
    /// scoped sessions exactly the increment of the unrestricted table, and
    /// does not visit the other sessions' invocations.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn session_scoped_increments_equal_the_unrestricted_increments_2939() {
        let store = crate::store::Store::open_in_memory().expect("store");
        let a = "00000000-0000-0000-0000-00000000000a";
        let b = "00000000-0000-0000-0000-00000000000b";
        let launch = "session.launch.fresh";
        let resume = "session.continue.resume";
        insert_invocation(&store, "a1", launch, a, Some(0.61), 1);
        insert_invocation(&store, "a2", resume, a, Some(0.90), 2);
        insert_invocation(&store, "a3", resume, a, Some(0.20), 3);
        insert_invocation(&store, "a4", resume, a, None, 4);
        insert_invocation(&store, "a5", "session.turn", a, Some(2.0), 5);
        insert_invocation(&store, "b1", launch, b, Some(1.0), 2);
        insert_invocation(&store, "b2", resume, b, Some(1.5), 8);
        let rows = |sql: &str, params: &[&str]| {
            let mut stmt = store.conn.prepare(sql).unwrap();
            stmt.query_map(rusqlite::params_from_iter(params), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<f64>>(1)?))
            })
            .unwrap()
            .collect::<Result<std::collections::BTreeMap<_, _>, _>>()
            .unwrap()
        };
        let full = rows(
            &format!("SELECT invocation_id, cost_increment_usd FROM ({COST_INCREMENT_SQL})"),
            &[],
        );
        let scoped = rows(
            concat!(
                "SELECT invocation_id, cost_increment_usd FROM (",
                cost_increment_for_session_sql!(),
                ")"
            ),
            &[a],
        );
        let want: std::collections::BTreeMap<_, _> = full
            .into_iter()
            .filter(|(id, _)| id.starts_with('a'))
            .collect();
        assert_eq!(want.len(), 5);
        assert_eq!(scoped, want);
        assert_eq!(
            cost_increment_for_ids_sql!().replace("SELECT id FROM ids", "?1"),
            cost_increment_for_session_sql!(),
            "the two scoped texts differ only in their session set"
        );
    }

    /// #3534: a rotation successor's first row (`session.rotate.child`) carries
    /// the session's running total and its resumes continue it, so a resume is
    /// charged its growth over that row, not its whole running total again.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_resume_after_a_rotation_row_is_charged_its_growth_only_3534() {
        let store = crate::store::Store::open_in_memory().expect("store");
        let a = "00000000-0000-0000-0000-00000000000a";
        insert_invocation(&store, "a1", "session.rotate.child", a, Some(0.97), 1);
        insert_invocation(&store, "a2", "session.continue.resume", a, Some(1.10), 2);
        insert_invocation(&store, "a3", "session.continue.resume", a, Some(1.50), 3);
        let increment = |id: &str| -> f64 {
            store
                .conn
                .query_row(
                    &format!(
                        "SELECT cost_increment_usd FROM ({COST_INCREMENT_SQL}) WHERE invocation_id = ?1"
                    ),
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!((increment("a1") - 0.97).abs() < 1e-9);
        assert!((increment("a2") - 0.13).abs() < 1e-9, "{}", increment("a2"));
        assert!((increment("a3") - 0.40).abs() < 1e-9);
        let total = store
            .session_model_invocation_cost_total(a.parse().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            (total - 1.50).abs() < 1e-9,
            "the session total is its last running total: {total}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    fn insert_created(
        store: &crate::store::Store,
        id: &str,
        purpose: &str,
        provider: &str,
        session: &str,
        cost: f64,
        created_at: &str,
    ) {
        store
            .conn
            .execute(
                "INSERT INTO model_invocations(id, purpose, invocation_kind, foreground,
                                               paid_risk, admission_status, status, provider,
                                               model, trigger_source, session_id,
                                               estimated_cost_usd, created_at)
                 VALUES(?1, ?2, 'session_lifecycle', 'foreground', 'paid_capable', 'admitted',
                        'completed', ?3, 'claude-opus-test', 'test', ?4, ?5, ?6)",
                rusqlite::params![id, purpose, provider, session, cost, created_at],
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    fn increments_of(store: &crate::store::Store) -> std::collections::BTreeMap<String, f64> {
        let rows = |sql: &str| {
            store
                .conn
                .prepare(sql)
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<std::collections::BTreeMap<String, f64>, _>>()
                .unwrap()
        };
        let whole = rows(&format!(
            "SELECT invocation_id, cost_increment_usd FROM ({COST_INCREMENT_SQL})"
        ));
        let scoped = rows(concat!(
            "WITH ids(id) AS (SELECT DISTINCT session_id FROM model_invocations)
             SELECT invocation_id, cost_increment_usd FROM (",
            cost_increment_for_ids_sql!(),
            ")"
        ));
        assert_eq!(scoped, whole);
        whole
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn claude_launch_and_resume_rows_sum_to_their_own_costs_7799() {
        let store = crate::store::Store::open_in_memory().expect("store");
        let launched = "00000000-0000-0000-0000-00000000000a";
        let rotated = "00000000-0000-0000-0000-00000000000b";
        let launch = "session.launch.fresh";
        let resume = "session.continue.resume";
        let rows = [
            ("a1", launch, launched, 1.712),
            ("a2", resume, launched, 0.313),
            ("a3", resume, launched, 0.125),
            ("a4", resume, launched, 1.237),
            ("a5", resume, launched, 0.069),
            ("b1", "session.rotate.child", rotated, 0.2),
            ("b2", resume, rotated, 0.3),
            ("b3", resume, rotated, 0.7),
        ];
        for (minute, (id, purpose, session, cost)) in rows.into_iter().enumerate() {
            let at = format!("2026-11-25T05:{minute:02}:00.000000000Z");
            insert_created(&store, id, purpose, "Claude", session, cost, &at);
        }
        let increments = increments_of(&store);
        for (id, _, _, cost) in rows {
            assert!(
                (increments[id] - cost).abs() < 1e-9,
                "{id}: {} vs {cost}",
                increments[id]
            );
        }
        for (session, want) in [(launched, 3.456), (rotated, 1.2)] {
            let total = store
                .session_model_invocation_cost_total(session.parse().unwrap())
                .unwrap()
                .unwrap();
            assert!((total - want).abs() < 1e-9, "{session}: {total} vs {want}");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn only_running_total_rows_are_differenced_7799() {
        let store = crate::store::Store::open_in_memory().expect("store");
        let claude = "00000000-0000-0000-0000-00000000000c";
        let codex = "00000000-0000-0000-0000-00000000000d";
        let launch = "session.launch.fresh";
        let resume = "session.continue.resume";
        for (id, purpose, cost, time) in [
            ("c1", launch, 1.0, "19:00:00"),
            ("c2", resume, 2.5, "19:19:59"),
            ("c3", resume, 0.4, "19:20:00"),
            ("c4", resume, 0.9, "19:28:00"),
        ] {
            let at = format!("2026-11-06T{time}.000000000Z");
            insert_created(&store, id, purpose, "Claude", claude, cost, &at);
        }
        for (id, purpose, cost, minute) in [("d1", launch, 1.0, 1), ("d2", resume, 1.5, 2)] {
            let at = format!("2026-11-25T05:{minute:02}:00.000000000Z");
            insert_created(&store, id, purpose, "Codex", codex, cost, &at);
        }
        let increments = increments_of(&store);
        for (id, want) in [
            ("c1", 1.0),
            ("c2", 1.5),
            ("c3", 0.4),
            ("c4", 0.9),
            ("d1", 1.0),
            ("d2", 0.5),
        ] {
            assert!(
                (increments[id] - want).abs() < 1e-9,
                "{id}: {} vs {want}",
                increments[id]
            );
        }
    }

    /// `sessions` unrelated sessions of `rows` cumulative launch/resume rows
    /// each, none of them the sessions a consumer under test reads.
    fn seed_unrelated_sessions(store: &crate::store::Store, sessions: usize, rows: usize) {
        for session in 0..sessions {
            let session_id = format!("00000000-0000-0000-0001-{session:012}");
            for row in 0..rows {
                insert_invocation(
                    store,
                    &format!("u-{session}-{row}"),
                    "session.continue.resume",
                    &session_id,
                    Some(0.1 * (row + 1) as f64),
                    (row % 50) as u32,
                );
            }
        }
    }

    /// #330 (hub #2972): `session_model_invocation_cost_total` reads one
    /// session, so it sorts only that session's window. The total equals the sum
    /// of the unrestricted increments, and its VM-step count (not wall clock)
    /// does not grow with the invocations of unrelated sessions, while the
    /// unrestricted derived table does.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn session_cost_total_equals_the_unrestricted_sum_and_ignores_unrelated_sessions_330() {
        use crate::sandbox::startup_restore_tests::vm_ops_during;

        let a = "00000000-0000-0000-0000-00000000000a";
        let unrestricted_sum = |store: &crate::store::Store| -> f64 {
            store
                .conn
                .query_row(
                    &format!(
                        "SELECT SUM(ci.cost_increment_usd) FROM model_invocations mi
                         JOIN ({COST_INCREMENT_SQL}) ci ON ci.invocation_id = mi.id
                         WHERE mi.session_id = ?1 AND mi.admission_status = 'admitted'
                           AND ci.cost_increment_usd IS NOT NULL"
                    ),
                    [a],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let seed_target = |store: &crate::store::Store| {
            insert_invocation(store, "a1", "session.launch.fresh", a, Some(0.61), 1);
            insert_invocation(store, "a2", "session.continue.resume", a, Some(0.90), 2);
            insert_invocation(store, "a3", "session.continue.resume", a, Some(0.20), 3);
            insert_invocation(store, "a4", "session.continue.resume", a, None, 4);
            insert_invocation(store, "a5", "session.turn", a, Some(2.0), 5);
        };
        let measure = |unrelated_rows: usize| {
            let mut store = crate::store::Store::open_in_memory().expect("store");
            seed_target(&store);
            seed_unrelated_sessions(&store, 20, unrelated_rows);
            let (total, scoped_ops) = vm_ops_during(&mut store, |store| {
                store.session_model_invocation_cost_total(a.parse().unwrap())
            });
            let total = total.unwrap().unwrap();
            let want = unrestricted_sum(&store);
            assert!((total - want).abs() < 1e-9, "{total} vs {want}");
            assert!((total - (0.61 + 0.29 + 0.20 + 2.0)).abs() < 1e-9, "{total}");
            let (_, full_ops) = vm_ops_during(&mut store, |store| unrestricted_sum(store));
            (scoped_ops, full_ops)
        };
        let (scoped_small, full_small) = measure(2);
        let (scoped_large, full_large) = measure(30);
        eprintln!(
            "330 session total vm ops: scoped {scoped_small} -> {scoped_large}, \
             unrestricted {full_small} -> {full_large}"
        );
        assert!(
            scoped_large <= scoped_small + scoped_small / 20,
            "the scoped total must not grow with unrelated invocations: \
             {scoped_small} -> {scoped_large}"
        );
        assert!(
            full_large > full_small * 2,
            "the probe must see the unrestricted window grow: {full_small} -> {full_large}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn cumulative_purpose_list_matches_the_increment_sql() {
        for purpose in SESSION_LIFECYCLE_PURPOSES {
            assert!(
                COST_INCREMENT_SQL.contains(&format!("'{purpose}'")),
                "{purpose}"
            );
        }
        assert_eq!(
            COST_INCREMENT_SQL.matches("'session.").count(),
            SESSION_LIFECYCLE_PURPOSES.len()
        );
    }
}
