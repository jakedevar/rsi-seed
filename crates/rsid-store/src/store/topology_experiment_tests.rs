//! #7217 S1: the variant registry and experiment tables of the experiment-substrate migration: the
//! transition triggers, the immutable definition, no delete, the frozen
//! experiment configuration and the schema caps.

use super::*;

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn store() -> Store {
    Store::open_in_memory().unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
const PROJECT: &str = "11111111-1111-4111-8111-111111111111";
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn variant(store: &Store, id: &str, name: &str, digest: &str) -> rusqlite::Result<usize> {
    store.conn.execute(
        "INSERT INTO topology_variants (id,project_id,name,definition_digest,definition_json,\
            parent_starter,parent_digest,patch_json,state,proposed_at) \
         VALUES (?1,?2,?3,?4,'{}','issue-pipeline',?5,'{}','proposed','2026-11-17T00:00:00.000000000Z')",
        rusqlite::params![id, PROJECT, name, digest, DIGEST],
    )
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn experiment(
    store: &Store,
    id: &str,
    share: i64,
    class: &str,
    state: &str,
) -> rusqlite::Result<usize> {
    store.conn.execute(
        "INSERT INTO topology_experiments (id,project_id,name,kind,parent_starter,issue_class,\
            seed,policy,arms_json,max_share_bp,min_per_arm,max_per_arm,arm_state_json,state,\
            config_digest,created_by_kind,created_at) \
         VALUES (?1,?2,'aa-1','aa','issue-pipeline',?3,'seed-12345678','fixed','[]',?4,20,40,'{}',?5,?6,'operator','2026-11-17T00:00:00.000000000Z')",
        rusqlite::params![id, PROJECT, class, share, state, DIGEST],
    )
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn variant_rows_are_immutable_undeletable_and_move_only_along_the_decision_table() {
    let store = store();
    let id = "22222222-2222-4222-8222-222222222222";
    variant(&store, id, "xp-a", DIGEST).unwrap();
    // Name must be an xp- name, ids lowercase canonical, digests unique per project.
    assert!(
        variant(
            &store,
            "33333333-3333-4333-8333-333333333333",
            "plain",
            "sha256:b"
        )
        .is_err()
    );
    assert!(
        variant(
            &store,
            "AAAAAAAA-3333-4333-8333-333333333333",
            "xp-b",
            "sha256:c"
        )
        .is_err()
    );
    assert!(
        variant(
            &store,
            "44444444-4444-4444-8444-444444444444",
            "xp-c",
            DIGEST
        )
        .is_err()
    );
    assert!(
        variant(
            &store,
            "55555555-5555-4555-8555-555555555555",
            "xp-a",
            "sha256:d"
        )
        .is_err()
    );

    // The definition, digest, parent and patch never change.
    for column in [
        "definition_json",
        "definition_digest",
        "parent_starter",
        "patch_json",
        "name",
    ] {
        let sql = format!("UPDATE topology_variants SET {column}='sha256:z' WHERE id=?1");
        assert!(store.conn.execute(&sql, [id]).is_err(), "{column}");
    }
    // proposed -> revoked is not a transition; approved needs a topology row.
    let set = |state: &str, topology: Option<&str>| {
        store.conn.execute(
            "UPDATE topology_variants SET state=?2,decided_at='2026-11-17T00:00:01.000000000Z',topology_id=?3 WHERE id=?1",
            rusqlite::params![id, state, topology],
        )
    };
    assert!(set("revoked", Some("t")).is_err());
    assert!(
        set("approved", None).is_err(),
        "an approved variant names its topology row"
    );
    set("approved", Some("66666666-6666-4666-8666-666666666666")).unwrap();
    assert!(set("rejected", None).is_err());
    assert!(set("proposed", None).is_err());
    set("revoked", Some("66666666-6666-4666-8666-666666666666")).unwrap();
    // Revoked is terminal; no row is ever deleted.
    assert!(set("approved", Some("66666666-6666-4666-8666-666666666666")).is_err());
    assert!(
        store
            .conn
            .execute(
                "UPDATE topology_variants SET decision_note='x' WHERE id=?1",
                [id]
            )
            .is_err()
    );
    assert!(
        store
            .conn
            .execute("DELETE FROM topology_variants", [])
            .is_err()
    );
    let note = "n".repeat(2001);
    let other = "77777777-7777-4777-8777-777777777777";
    variant(&store, other, "xp-d", "sha256:e").unwrap();
    assert!(
        store
            .conn
            .execute(
                "UPDATE topology_variants SET decision_note=?2 WHERE id=?1",
                rusqlite::params![other, note]
            )
            .is_err()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn experiment_caps_class_freeze_and_one_live_per_class_are_enforced_by_the_schema() {
    let store = store();
    let first = "88888888-8888-4888-8888-888888888888";
    // The experimental share is capped at 30% and the sensitive class excluded.
    assert!(
        experiment(
            &store,
            "99999999-9999-4999-8999-999999999999",
            3001,
            "ordinary",
            "draft"
        )
        .is_err()
    );
    assert!(
        experiment(
            &store,
            "99999999-9999-4999-8999-999999999999",
            3000,
            "sensitive",
            "draft"
        )
        .is_err()
    );
    experiment(&store, first, 3000, "ordinary", "draft").unwrap();

    // The configuration is mutable only in draft; the arm state always is.
    store
        .conn
        .execute(
            "UPDATE topology_experiments SET max_share_bp=2000 WHERE id=?1",
            [first],
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE topology_experiments SET state='running' WHERE id=?1",
            [first],
        )
        .unwrap();
    for column in [
        "max_share_bp=1000",
        "seed='another-seed-1'",
        "arms_json='[1]'",
        "issue_class='interface'",
        "policy='fixed'",
    ] {
        let sql = format!("UPDATE topology_experiments SET {column} WHERE id=?1");
        assert!(store.conn.execute(&sql, [first]).is_err(), "{column}");
    }
    store
        .conn
        .execute(
            "UPDATE topology_experiments SET arm_state_json='{\"a\":\"paused\"}',row_version=2 WHERE id=?1",
            [first],
        )
        .unwrap();
    // One running or paused experiment per project, parent and class.
    assert!(
        experiment(
            &store,
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            1000,
            "ordinary",
            "running"
        )
        .is_err()
    );
    experiment(
        &store,
        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        1000,
        "interface",
        "running",
    )
    .unwrap();
    assert!(
        store
            .conn
            .execute("DELETE FROM topology_experiments", [])
            .is_err()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn execution_experiment_index_serves_the_arm_count_without_a_scan() {
    let store = store();
    let plan: String = store
        .conn
        .query_row(
            "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM topology_executions \
             WHERE json_extract(input_json,'$._rsi_experiment.experiment_id')='x'",
            [],
            |row| row.get(3),
        )
        .unwrap();
    assert!(plan.contains("topology_executions_experiment"), "{plan}");
}
