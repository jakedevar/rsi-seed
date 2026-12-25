//! Tests of red scent deposits and the export (hub #7221).

use super::*;
use serde_json::json;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// A fixed instant: no test reads the live clock.
fn clock() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-17T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn receipt() -> Value {
    json!({
        "failures": [
            {"package":"p","kind":"lib","target":"p","test":"a::red_on_base"},
            {"package":"p","kind":"lib","target":"p","test":"a::mine_only"},
            {"package":"p","kind":"lib","target":"p","test":"a::fork_point_only"},
        ],
        "baseline_reds": [
            {"package":"p","kind":"lib","target":"p","test":"a::red_on_base"},
            {"package":"p","kind":"lib","target":"p","test":"a::fork_point_only"},
        ],
        "stale_base_reds": [
            {"package":"p","kind":"lib","target":"p","test":"a::fork_point_only"},
        ],
        "baseline_comparison": {
            "status": "complete", "base": "origin/rolling", "base_commit": SHA,
            "checked": [
                {"package":"p","kind":"lib","target":"p","test":"a::red_on_base"},
                {"package":"p","kind":"lib","target":"p","test":"a::mine_only"},
                {"package":"p","kind":"lib","target":"p","test":"a::fork_point_only"},
            ],
        },
    })
}

fn find<'a>(all: &'a [Sighting], test: &str, source: &str) -> Option<&'a Sighting> {
    all.iter().find(|s| s.test == test && s.source == source)
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_complete_replay_on_the_rolling_base_yields_red_green_and_worker_facts() {
    let all = sightings_from_receipt("origin/rolling", &receipt());
    let red = find(&all, "a::red_on_base", SOURCE_BASE_RUN).unwrap();
    assert!(red.red && red.rolling_sha.as_deref() == Some(SHA));
    // Red only on the worker's source: green on the base, never a base red.
    let mine = find(&all, "a::mine_only", SOURCE_BASE_RUN).unwrap();
    assert!(!mine.red);
    // Red at the fork point but passing on the tip is not a red on rolling.
    let fork = find(&all, "a::fork_point_only", SOURCE_BASE_RUN).unwrap();
    assert!(!fork.red);
    assert_eq!(
        all.iter()
            .filter(|s| s.source == SOURCE_WORKER_RECEIPT && s.red)
            .count(),
        3
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn nothing_is_a_rolling_sighting_without_a_rolling_base_a_complete_replay_and_a_commit() {
    let mut incomplete = receipt();
    incomplete["baseline_comparison"]["status"] = json!("incomplete");
    let mut no_commit = receipt();
    no_commit["baseline_comparison"]["base_commit"] = Value::Null;
    for (base, receipt) in [
        ("origin/rolling", incomplete),
        ("origin/rolling", no_commit),
        ("origin/some-branch", receipt()),
        ("HEAD", receipt()),
    ] {
        let all = sightings_from_receipt(base, &receipt);
        assert!(
            all.iter().all(|s| s.source == SOURCE_WORKER_RECEIPT),
            "{base}: {all:?}"
        );
    }
}

fn store_with_project() -> (Store, Uuid) {
    (Store::open_in_memory().expect("store"), Uuid::new_v4())
}

fn deposit(
    store: &Store,
    project: Uuid,
    evidence: &str,
    session: Option<Uuid>,
    sighting: &Sighting,
    now: DateTime<Utc>,
) {
    insert_in(&store.conn, project, evidence, session, sighting, now).unwrap();
}

fn sighting(test: &str, source: &'static str, red: bool, sha: Option<&str>) -> Sighting {
    Sighting {
        test: test.into(),
        source,
        red,
        rolling_sha: sha.map(str::to_owned),
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn export_keeps_the_newest_rolling_red_and_green_and_counts_other_sessions() {
    let (store, project) = store_with_project();
    let now = clock();
    let ago = |minutes| now - chrono::Duration::minutes(minutes);
    let (me, other_a, other_b) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let t = "m::t";
    deposit(
        &store,
        project,
        "g1",
        None,
        &sighting(t, SOURCE_GATE_BASE_RED, true, Some("aa")),
        ago(300),
    );
    deposit(
        &store,
        project,
        "j1",
        Some(other_a),
        &sighting(t, SOURCE_BASE_RUN, true, Some("bb")),
        ago(120),
    );
    deposit(
        &store,
        project,
        "j2",
        Some(other_b),
        &sighting(t, SOURCE_BASE_RUN, false, Some("cc")),
        ago(30),
    );
    for (id, session) in [
        ("w1", me),
        ("w2", other_a),
        ("w3", other_a),
        ("w4", other_b),
    ] {
        deposit(
            &store,
            project,
            id,
            Some(session),
            &sighting(t, SOURCE_WORKER_RECEIPT, true, None),
            ago(10),
        );
    }
    // Another project's sightings never cross.
    deposit(
        &store,
        Uuid::new_v4(),
        "x",
        None,
        &sighting("m::foreign", SOURCE_GATE_BASE_RED, true, Some("zz")),
        ago(1),
    );
    let export = store.red_scent_export(project, Some(me), now).unwrap();
    assert_eq!(export.len(), 1);
    let entry = &export[t];
    assert_eq!(entry.red_on_rolling.as_ref().unwrap().sha, "bb");
    assert_eq!(entry.green_on_rolling.as_ref().unwrap().sha, "cc");
    assert_eq!(
        entry.other_session_reds, 2,
        "me is excluded, other_a counts once"
    );
    assert_eq!(entry.counts[SOURCE_WORKER_RECEIPT], 4);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn sightings_outside_the_window_are_not_exported_and_replays_are_idempotent() {
    let (store, project) = store_with_project();
    let now = clock();
    let old = now - chrono::Duration::seconds(RED_SCENT_WINDOW_SECS + 60);
    let s = sighting("m::old", SOURCE_GATE_BASE_RED, true, Some("aa"));
    deposit(&store, project, "g", None, &s, old);
    assert!(
        store
            .red_scent_export(project, None, now)
            .unwrap()
            .is_empty()
    );
    let fresh = sighting("m::new", SOURCE_GATE_BASE_RED, true, Some("aa"));
    deposit(&store, project, "g", None, &fresh, now);
    deposit(&store, project, "g", None, &fresh, now);
    let export = store.red_scent_export(project, None, now).unwrap();
    assert_eq!(export["m::new"].counts[SOURCE_GATE_BASE_RED], 1);
}

fn settle_scoped(source: ScopedToolSource, base: &str) -> (Store, Uuid, Uuid) {
    use crate::store::agent_jobs::NewAgentJob;
    use rsi_common::agent_jobs::{JobWake, ScopedToolProvenanceV1};
    let store = Store::open_in_memory().expect("store");
    let (project, owner, id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let params: JobParams = serde_json::from_value(json!({
        "kind": "test", "scoped_test": {"base": base}
    }))
    .unwrap();
    let new = NewAgentJob {
        id,
        owner_session_id: owner,
        project_id: Some(project),
        name: None,
        params,
        cwd: "/tmp/sandbox".into(),
        unit_name: format!("seed-job-{id}"),
        log_path: format!("/tmp/jobs/{id}.log"),
        status_path: format!("/tmp/jobs/{id}.status"),
        idempotency_key: None,
        wake: JobWake::None,
    };
    let now = clock();
    store.insert_agent_job(&new, now).unwrap();
    store
        .record_agent_job_scoped_tool(
            id,
            &ScopedToolProvenanceV1 {
                source,
                path: "/tool".into(),
                rev: Some("a".repeat(40)),
                files: vec![],
                behind_rolling: None,
            },
        )
        .unwrap();
    let result = AgentJobResultV1 {
        exit_code: Some(1),
        receipt: Some(receipt()),
        ..AgentJobResultV1::default()
    };
    store
        .settle_agent_job(id, JobState::Failed, &result, false, now)
        .unwrap();
    (store, project, owner)
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn settlement_deposits_from_a_trusted_tool_only() {
    let (store, project, owner) = settle_scoped(ScopedToolSource::Rolling, "origin/rolling");
    let export = store.red_scent_export(project, None, clock()).unwrap();
    assert_eq!(
        export["a::red_on_base"]
            .red_on_rolling
            .as_ref()
            .unwrap()
            .sha,
        SHA
    );
    assert!(export["a::mine_only"].red_on_rolling.is_none());
    assert_eq!(
        export["a::mine_only"]
            .green_on_rolling
            .as_ref()
            .unwrap()
            .sha,
        SHA
    );
    assert_eq!(export["a::mine_only"].other_session_reds, 1);
    let own = store
        .red_scent_export(project, Some(owner), clock())
        .unwrap();
    assert_eq!(own["a::mine_only"].other_session_reds, 0);
    for (source, base) in [
        (ScopedToolSource::Candidate, "origin/rolling"),
        (ScopedToolSource::Sandbox, "origin/rolling"),
    ] {
        let (store, project, _) = settle_scoped(source, base);
        assert!(
            store
                .red_scent_export(project, None, clock())
                .unwrap()
                .is_empty()
        );
    }
    let (store, project, _) = settle_scoped(ScopedToolSource::Rolling, "origin/some-branch");
    let export = store.red_scent_export(project, None, clock()).unwrap();
    assert!(
        export
            .values()
            .all(|e| e.red_on_rolling.is_none() && e.green_on_rolling.is_none())
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn gate_base_reds_deposit_on_the_rolling_tip_and_a_missing_or_malformed_tip_deposits_nothing() {
    let (store, project) = store_with_project();
    let entry = Uuid::new_v4();
    note_gate_base_reds_in(&store.conn, project, entry, Some(SHA), &["g::red"], clock());
    note_gate_base_reds_in(&store.conn, project, entry, None, &["g::none"], clock());
    note_gate_base_reds_in(
        &store.conn,
        project,
        entry,
        Some("origin/rolling"),
        &["g::ref"],
        clock(),
    );
    let export = store.red_scent_export(project, None, clock()).unwrap();
    assert_eq!(export.keys().collect::<Vec<_>>(), ["g::red"]);
    assert_eq!(
        export["g::red"].red_on_rolling.as_ref().unwrap().source,
        SOURCE_GATE_BASE_RED
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn the_storage_drops_a_rolling_sha_on_a_worker_receipt_and_a_green_gate_red() {
    let (store, project) = store_with_project();
    let now = clock();
    // `INSERT OR IGNORE` makes the CHECKs drop a malformed row silently (a replay
    // key collision and a bad shape are both no-ops), never an error.
    for bad in [
        sighting("m::a", SOURCE_WORKER_RECEIPT, true, Some("aa")),
        sighting("m::b", SOURCE_BASE_RUN, true, None),
        sighting("m::c", SOURCE_GATE_BASE_RED, false, Some("aa")),
    ] {
        insert_in(&store.conn, project, "e", None, &bad, now).unwrap();
    }
    let rows: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM test_red_sightings", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0);
}
