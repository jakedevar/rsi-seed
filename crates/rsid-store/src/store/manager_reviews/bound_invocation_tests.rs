//! #6140/#6152: which bound reviewer invocation is still the reviewer's live
//! turn (`MANAGER_REVIEW_BOUND_INVOCATION_LIVE_SQL`), over the store rows the
//! Harness call control writes: the launch root, its `session.harness.turn`
//! children and their `retry_of_invocation_id` chain.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::test_support::test_session;
use rsi_common::types::SessionProvider;

fn stamp() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn running_harness_session(store: &Store) -> Uuid {
    let id = Uuid::new_v4();
    let mut session = test_session(id, "/tmp/review-6152".into());
    session.status = SessionStatus::Running;
    session.provider = SessionProvider::Harness;
    store.insert_session(&session).unwrap();
    id
}

/// One admitted Harness model invocation of `session` with the given lineage.
fn invocation(
    store: &Store,
    session: Uuid,
    purpose: &str,
    status: &str,
    parent: Option<Uuid>,
    retry_of: Option<Uuid>,
) -> Uuid {
    let id = Uuid::new_v4();
    store
        .conn
        .execute(
            "INSERT INTO model_invocations(
                id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
                provider,model,trigger_source,session_id,parent_invocation_id,
                retry_of_invocation_id,error_class,policy_snapshot_json,usage_confidence,
                created_at)
             VALUES(?1,?2,'model','foreground','paid_capable','admitted',?3,
                'Harness','deepseek/deepseek-v4','session_harness',?4,?5,?6,
                CASE WHEN ?3='failed' THEN 'stream_fallback_required' END,
                '{}','unavailable',?7)",
            params![
                id.to_string(),
                purpose,
                status,
                session.to_string(),
                parent.map(|id| id.to_string()),
                retry_of.map(|id| id.to_string()),
                stamp()
            ],
        )
        .unwrap();
    id
}

/// A reviewer session bound to a launch root in `root_status`.
fn bound_root(store: &Store, root_status: &str) -> (Uuid, Uuid) {
    let session = running_harness_session(store);
    let root = invocation(
        store,
        session,
        "session.launch.fresh",
        root_status,
        None,
        None,
    );
    store
        .conn
        .execute(
            "UPDATE sessions SET model_invocation_id=?2 WHERE id=?1",
            params![session.to_string(), root.to_string()],
        )
        .unwrap();
    (session, root)
}

fn live(store: &Store, session: Uuid, root: Uuid) -> bool {
    store
        .manager_review_bound_invocation_live(session, root)
        .unwrap()
}

/// #6152: the first model request fails (the root settles `failed`) and the
/// loop retries it inside the turn as a `session.harness.turn` child that is
/// `retry_of` the root. The turn is live through that retry and through a
/// failed-then-retried chain under it (`prior_invocation_id` of each retry is
/// the previous failed request), and ends with the session.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn failed_root_retried_in_turn_is_the_live_turn_6152() {
    let store = Store::open_in_memory().unwrap();
    let (session, root) = bound_root(&store, "failed");
    let turn = "session.harness.turn";
    let first = invocation(&store, session, turn, "running", Some(root), Some(root));
    assert!(live(&store, session, root));
    store
        .conn
        .execute(
            "UPDATE model_invocations SET status='failed',error_class='provider_rate_limited'
              WHERE id=?1",
            [first.to_string()],
        )
        .unwrap();
    let second = invocation(&store, session, turn, "running", Some(root), Some(first));
    assert!(live(&store, session, root));
    store
        .conn
        .execute(
            "UPDATE model_invocations SET status='completed' WHERE id=?1",
            [second.to_string()],
        )
        .unwrap();
    invocation(&store, session, turn, "running", Some(root), None);
    assert!(live(&store, session, root));
    store
        .update_session_status(session, SessionStatus::Completed)
        .unwrap();
    assert!(!live(&store, session, root));
}

/// #6152: a failed root with no in-turn retry is a turn that ended, as
/// before; so is a failed root whose only "retry" is outside the reviewer's
/// lineage (another session, another root, a compaction request) or a turn
/// child that does not retry the root.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn failed_root_without_in_turn_retry_is_stranded_6152() {
    let store = Store::open_in_memory().unwrap();
    let (session, root) = bound_root(&store, "failed");
    assert!(!live(&store, session, root));
    for wrong in ["session", "parent", "purpose", "not_a_retry"] {
        let store = Store::open_in_memory().unwrap();
        let (session, root) = bound_root(&store, "failed");
        let (other_session, other_root) = bound_root(&store, "failed");
        let (child_session, parent, purpose, retry_of) = match wrong {
            "session" => (other_session, root, "session.harness.turn", Some(root)),
            "parent" => (session, other_root, "session.harness.turn", Some(root)),
            "purpose" => (session, root, "session.harness.compaction", Some(root)),
            _ => (session, root, "session.harness.turn", None),
        };
        invocation(
            &store,
            child_session,
            purpose,
            "running",
            Some(parent),
            retry_of,
        );
        assert!(!live(&store, session, root), "{wrong}");
    }
}

/// #6140 unchanged: a running root is live; a completed root is live only
/// with an admitted `session.harness.turn` child in the same session.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn running_and_completed_roots_keep_the_6140_rule() {
    let store = Store::open_in_memory().unwrap();
    let (session, root) = bound_root(&store, "running");
    assert!(live(&store, session, root));
    let (session, root) = bound_root(&store, "completed");
    assert!(!live(&store, session, root));
    invocation(
        &store,
        session,
        "session.harness.turn",
        "completed",
        Some(root),
        None,
    );
    assert!(live(&store, session, root));
    let (session, root) = bound_root(&store, "cancelled");
    invocation(
        &store,
        session,
        "session.harness.turn",
        "running",
        Some(root),
        Some(root),
    );
    assert!(!live(&store, session, root));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn local_turn_and_retry_keep_the_bound_root_live_9228() {
    for status in ["completed", "failed"] {
        let store = Store::open_in_memory().unwrap();
        let (session, root) = bound_root(&store, status);
        invocation(
            &store,
            session,
            "session.openai_compatible.turn",
            "running",
            Some(root),
            (status == "failed").then_some(root),
        );
        assert!(live(&store, session, root));
        store
            .update_session_status(session, SessionStatus::Completed)
            .unwrap();
        assert!(!live(&store, session, root));
    }
}

/// #6345/#6250: the rows a Harness reviewer holds while it waits inside its
/// turn. In an outage-window wait (#6333) every admitted request of the step
/// has failed and nothing is running: the next retry is admitted only after
/// the wait, but the loop opens the window only after an in-turn retry of the
/// root was admitted, so the failed root is still the live turn. In an
/// overflow compaction the retry is admitted before the compaction call, so a
/// running retry and a running compaction child sit under the failed root.
/// Both release when the session ends: no reviewer is held once dead.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn a_harness_reviewer_waiting_inside_its_turn_is_held_until_it_settles_6345() {
    let turn = "session.harness.turn";
    for end in [SessionStatus::Completed, SessionStatus::Failed] {
        // Outage-window wait: root and every retry failed, none running.
        let store = Store::open_in_memory().unwrap();
        let (session, root) = bound_root(&store, "failed");
        let first = invocation(&store, session, turn, "failed", Some(root), Some(root));
        invocation(&store, session, turn, "failed", Some(root), Some(first));
        assert!(live(&store, session, root), "outage wait is held");
        store.update_session_status(session, end).unwrap();
        assert!(!live(&store, session, root), "released after {end:?}");

        // Overflow compaction: the retry admitted first, then the compaction.
        let store = Store::open_in_memory().unwrap();
        let (session, root) = bound_root(&store, "failed");
        invocation(&store, session, turn, "running", Some(root), Some(root));
        invocation(
            &store,
            session,
            "session.harness.compaction",
            "running",
            Some(root),
            None,
        );
        assert!(live(&store, session, root), "overflow compaction is held");
        store.update_session_status(session, end).unwrap();
        assert!(!live(&store, session, root), "released after {end:?}");
    }
}

/// The `completed` arm of a "live turn" clause, with its row alias unified, so
/// definitions written against different aliases can be compared as text.
fn completed_arm(sql: &str, alias: &str) -> String {
    let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let start = flat
        .find(&format!("{alias}.status='completed'"))
        .unwrap_or_else(|| panic!("no completed arm over alias {alias}"));
    let end_marker = "turn.admission_status='admitted'";
    let end = start
        + flat[start..]
            .find(end_marker)
            .unwrap_or_else(|| panic!("no admitted child in the arm over {alias}"))
        + end_marker.len();
    flat[start..end]
        .replace(&format!("{alias}."), "X.")
        .replace("=s.id", "=X.session_id")
}

/// Hub #6143: the rebind's "live turn" is one rule, written four times because
/// SQL must be statically resolvable (the bound-root check, both continuation
/// proofs and the forward trigger). The copies must stay one text.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn rebind_live_turn_clause_is_one_text_in_all_four_definitions_6143() {
    let bound = completed_arm(MANAGER_REVIEW_BOUND_INVOCATION_LIVE_SQL, "root");
    let resume_lead = completed_arm(MANAGER_REVIEW_RESUME_LEAD_ROOT_SQL, "m");
    let restart = completed_arm(MANAGER_REVIEW_RESTART_ROOT_SQL, "m");
    let trigger = completed_arm(
        super::super::manager_review_turn_purposes::LOCAL_TURN_FORWARD_SQL,
        "new_invocation",
    );
    assert!(
        bound.contains("turn.purpose IN ('session.harness.turn','session.openai_compatible.turn')")
    );
    assert_eq!(resume_lead, bound);
    assert_eq!(restart, bound);
    assert_eq!(trigger, bound);
    // Both continuation proofs keep `running` as the other disjunct, and a
    // proof that does not require a live turn stays unconditional.
    for sql in [
        MANAGER_REVIEW_RESUME_LEAD_ROOT_SQL,
        MANAGER_REVIEW_RESTART_ROOT_SQL,
    ] {
        let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("=0 OR m.status='running' OR (m.status='completed'"));
    }
}

/// #9153: a rebind statement that does not parse fails only in the caller's sandbox, so prepare each one here.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
#[test]
fn rebind_statements_parse_with_their_parameter_counts_9153() {
    let store = Store::open_in_memory().unwrap();
    for (sql, parameters) in [
        (MANAGER_REVIEW_BOUND_INVOCATION_LIVE_SQL, 2),
        (MANAGER_REVIEW_RESUME_LEAD_ROOT_SQL, 5),
        (MANAGER_REVIEW_RESTART_ROOT_SQL, 7),
    ] {
        let statement = store.conn.prepare(sql).unwrap();
        assert_eq!(statement.parameter_count(), parameters);
    }
}
