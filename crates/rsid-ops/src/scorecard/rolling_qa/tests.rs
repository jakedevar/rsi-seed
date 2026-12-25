use super::*;
use crate::store::Store;
use chrono::TimeDelta;
use serde_json::{Value, json};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const HOUR: u64 = ROLLING_QA_WINDOW_NANOS / 168;

fn hour(offset: i64) -> DateTime<Utc> {
    parse("2026-11-22T00:00:00Z").unwrap() + TimeDelta::hours(offset)
}

struct Fixture {
    store: Store,
    project: Uuid,
    batch: Uuid,
}

impl Fixture {
    fn new() -> Self {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let batch = Uuid::new_v4();
        store.conn.execute(
            "INSERT INTO rolling_queue_batches(id,project_id,state,member_ids_json,member_count,created_at,row_version)
             VALUES (?1,?2,'gating','[]',1,?3,1)",
            params![batch.to_string(), project.to_string(), timestamp(hour(-20))],
        ).unwrap();
        Self {
            store,
            project,
            batch,
        }
    }

    fn publish(&self, sha: &str, at: i64) -> String {
        self.publication(self.project, "rsi", sha, at, "")
    }

    fn publication(&self, project: Uuid, gate: &str, sha: &str, at: i64, detail: &str) -> String {
        let id = Uuid::new_v4().to_string();
        self.store.conn.execute(
            "INSERT INTO rolling_queue_entries(id,project_id,repo_path,source_commit,source_session_id,
                binding,hot_files_json,test_filters_json,state,outcome_json,idempotency_key,
                batch_id,enqueued_at,finished_at,row_version,gate)
             VALUES (?1,?2,'/tmp/repo',?3,?1,'unbound','[]','[]','published',?4,?1,?5,?6,?7,1,?8)",
            params![id, project.to_string(), sha, json!({"landed_sha":sha,"detail":detail}).to_string(),
                self.batch.to_string(), timestamp(hour(at - 1)), timestamp(hour(at)), gate],
        ).unwrap();
        id
    }

    fn event(&self, entry: Option<&str>, kind: &str, at: DateTime<Utc>, detail: Value) -> i64 {
        self.store
            .conn
            .execute(
                "INSERT INTO rolling_queue_events(batch_id,kind,entry_id,detail_json,at)
             VALUES (?1,?2,?3,?4,?5)",
                params![
                    self.batch.to_string(),
                    kind,
                    entry,
                    detail.to_string(),
                    timestamp(at)
                ],
            )
            .unwrap();
        self.store.conn.last_insert_rowid()
    }

    fn pass(&self, entry: &str, sha: &str, at: i64, job: Uuid) -> i64 {
        self.event(
            Some(entry),
            "bounded_qa_finished",
            hour(at),
            json!({
                "job_id":job,"sha":sha,"passed":true,"exit_code":0,"terminal":"finished",
            }),
        )
    }

    fn cloud(&self, job: Uuid, requested: &str, at: i64, result: Value) {
        let job = job.to_string();
        self.store.conn.execute(
            "INSERT INTO agent_jobs(id,owner_session_id,project_id,kind,params_json,
                cwd,unit_name,log_path,status_path,state,created_at,finished_at,result_json,row_version)
             VALUES (?1,?1,?2,'cloud_sweep',?3,'/tmp/repo',?1,'log','status','succeeded',?4,?5,?6,1)",
            params![job,self.project.to_string(),json!({"kind":"cloud_sweep","sha":requested}).to_string(),
                timestamp(hour(at - 1)),timestamp(hour(at)),json!({"sweep": result}).to_string()],
        ).unwrap();
    }

    fn coverage(&mut self) -> ScorecardRollingQa {
        read(
            &mut self.store.conn,
            self.project,
            hour(0),
            hour(168),
            hour(170),
        )
    }
}

fn spans(coverage: &ScorecardRollingQa) -> [u64; 4] {
    let nanos = [
        coverage.green_nanos,
        coverage.pending_nanos,
        coverage.red_nanos,
        coverage.unknown_nanos,
    ];
    assert_eq!(nanos.iter().sum::<u64>(), coverage.window_nanos);
    nanos.map(|nanos| nanos / HOUR)
}

#[test]
fn worked_window_tracks_exact_sha_and_retains_tracked_red_provenance() {
    let mut f = Fixture::new();
    let a = f.publish(A, -2);
    let baseline_job = Uuid::new_v4();
    let baseline = f.pass(&a, A, -1, baseline_job);
    let b = f.publish(B, 48);
    let duplicate = f.publish(B, 48);
    let b_pass = Uuid::new_v4();
    let b_evidence = f.pass(&b, B, 52, b_pass);
    f.pass(&duplicate, B, 52, b_pass);
    f.pass(&duplicate, B, 60, b_pass);
    f.publication(
        f.project,
        "rsi",
        B,
        70,
        "already_on_rolling; gate_timing=none",
    );
    let recovered = f.publication(f.project, "rsi", A, 80, "prior integration commit");
    f.event(
        Some(&recovered),
        "already_landed",
        hour(80),
        json!({"tip":B}),
    );
    let red_job = Uuid::new_v4();
    let red = f.event(
        Some(&b),
        "bounded_qa_finished",
        hour(96),
        json!({
            "job_id":red_job,"sha":B,"passed":false,"terminal":"finished",
            "exit_code":101,"issue":42,"failing_tests":["rsi::tests::tracked"],
        }),
    );
    let c = f.publish(C, 100);
    f.event(
        Some(&c),
        "bounded_qa_finished",
        hour(104),
        json!({
            "job_id":Uuid::new_v4(),"sha":C,"passed":false,"terminal":"timed_out",
            "failing_tests":["rsi::tests::interrupted"],
        }),
    );
    f.event(
        Some(&c),
        "bounded_qa_capacity_deferred",
        hour(105),
        json!({"sha":C}),
    );
    f.event(Some(&c), "bounded_qa_retired", hour(106), json!({"sha":C}));
    f.pass(&c, C, 108, Uuid::new_v4());
    f.pass(&b, B, 110, Uuid::new_v4());
    let coverage = f.coverage();
    assert_eq!(spans(&coverage), [152, 12, 4, 0]);
    assert_eq!(coverage.reasons, []);
    let proof = &coverage.proofs;
    assert_eq!(proof.len(), 4);
    assert_eq!(
        (proof[0].from, proof[0].until, proof[0].verdict_at),
        (hour(0), hour(48), hour(-1))
    );
    assert_eq!(
        (proof[0].source, proof[0].job_id),
        (Source::QueueEvent(baseline), Some(baseline_job))
    );
    assert_eq!(proof[1].source, Source::QueueEvent(b_evidence));
    assert_eq!(
        (proof[2].source, proof[2].verdict, proof[2].job_id),
        (Source::QueueEvent(red), Verdict::Red, Some(red_job))
    );
    assert_eq!(
        (proof[3].tested_sha.as_str(), proof[3].until),
        (C, hour(168))
    );
}

#[test]
fn half_open_edition_matches_early_proof_and_prefers_bound_settlement_across_end() {
    let mut f = Fixture::new();
    let a = f.publish(A, 0);
    f.event(
        Some(&a),
        "qa_sha_passed",
        hour(-1),
        json!({
            "job_id":Uuid::new_v4(),"sha":A,"passed":true
        }),
    );
    let b = f.publish(B, 10);
    f.event(
        Some(&b),
        "bounded_qa_finished",
        hour(-1),
        json!({
            "job_id":Uuid::new_v4(),"sha":B,"passed":true,"credited":true
        }),
    );
    let job = Uuid::new_v4();
    f.event(
        Some(&b),
        "bounded_qa_requested",
        hour(165),
        json!({"job_id":job,"sha":B}),
    );
    f.cloud(job, B, 167, json!({"sha":B,"verdict":"GREEN"}));
    f.pass(&b, B, 168, job);
    f.publish(C, 168);
    let coverage = f.coverage();
    assert_eq!(spans(&coverage), [10, 158, 0, 0]);
    assert_eq!(coverage.reasons, []);
    assert_eq!(coverage.proofs[0].tested_sha, A);
    assert_eq!(coverage.proofs[0].verdict_at, hour(-1));
}

#[test]
fn standalone_typed_cloud_sweeps_go_red_on_known_failures_then_green() {
    let mut f = Fixture::new();
    let a = f.publish(A, -2);
    f.pass(&a, A, -1, Uuid::new_v4());
    let bad = Uuid::new_v4();
    f.cloud(
        bad,
        A,
        24,
        json!({"sha":A,"verdict":"GREEN","known_failures":["tracked"]}),
    );
    f.cloud(
        Uuid::new_v4(),
        A,
        30,
        json!({"sha":A,"verdict":"INCOMPLETE"}),
    );
    let good = Uuid::new_v4();
    f.cloud(good, A, 48, json!({"sha":A,"verdict":"GREEN"}));
    let coverage = f.coverage();
    assert_eq!(spans(&coverage), [144, 0, 24, 0]);
    assert_eq!(coverage.reasons, []);
    assert_eq!(
        (coverage.proofs[1].job_id, coverage.proofs[1].source),
        (Some(bad), Source::CloudSweep)
    );
    assert_eq!(
        (coverage.proofs[2].job_id, coverage.proofs[2].source),
        (Some(good), Source::CloudSweep)
    );
}

#[test]
fn conflicting_job_replays_and_equal_time_verdicts_leave_unknown_time() {
    let mut f = Fixture::new();
    let a = f.publish(A, 0);
    f.pass(&a, A, 0, Uuid::new_v4());
    let job = Uuid::new_v4();
    f.pass(&a, A, 24, job);
    f.pass(&a, B, 25, job);
    f.pass(&a, A, 48, Uuid::new_v4());
    f.event(
        Some(&a),
        "bounded_qa_finished",
        hour(48),
        json!({
            "sha":A,"passed":false,"terminal":"finished","failing_tests":["rsi::tests::failed"],
        }),
    );
    f.pass(&a, A, 72, Uuid::new_v4());
    let coverage = f.coverage();
    assert_eq!(spans(&coverage), [120, 0, 0, 48]);
    assert_eq!(coverage.reasons, [Gap::ConflictingVerdicts]);
}

#[test]
fn outside_scope_rows_and_ambiguous_recovery_do_not_supply_a_baseline() {
    let mut f = Fixture::new();
    let foreign = f.publication(Uuid::new_v4(), "rsi", B, -4, "");
    f.pass(&foreign, B, -2, Uuid::new_v4());
    let generic = f.publication(f.project, "generic_cargo", C, -1, "");
    f.pass(&generic, C, 24, Uuid::new_v4());
    f.publication(
        f.project,
        "rsi",
        B,
        12,
        "settled by restart reconcile after ancestry check",
    );
    f.publish(C, 48);
    let coverage = f.coverage();
    assert_eq!(spans(&coverage), [0, 120, 0, 48]);
    assert_eq!(
        coverage.reasons,
        [
            Gap::OpeningTipUnknown,
            Gap::PublicationHistory,
            Gap::NoVerifiedVerdict
        ]
    );
}

#[test]
fn observed_external_advance_ungrades_back_to_the_last_confirmation() {
    let mut f = Fixture::new();
    let a = f.publish(A, -2);
    f.pass(&a, A, -1, Uuid::new_v4());
    f.store
        .conn
        .execute(
            "UPDATE rolling_queue_batches SET member_ids_json=?1 WHERE id=?2",
            params![json!([a]).to_string(), f.batch.to_string()],
        )
        .unwrap();
    f.event(
        None,
        "regate_spent",
        hour(24),
        json!({"expected":A,"observed":B}),
    );
    let b = f.publish(B, 48);
    f.pass(&b, B, 52, Uuid::new_v4());
    let coverage = f.coverage();
    assert_eq!(spans(&coverage), [116, 4, 0, 48]);
    assert_eq!(
        coverage.reasons,
        [Gap::OpeningTipUnknown, Gap::PublicationHistory]
    );
}

#[test]
fn recovered_confirmation_before_the_cut_does_not_displace_proven_baseline() {
    let mut f = Fixture::new();
    let a = f.publish(A, -4);
    let job = Uuid::new_v4();
    let receipt = f.pass(&a, A, -3, job);
    let recovered = f.publication(f.project, "rsi", B, -2, "recorded integration commit");
    f.event(
        Some(&recovered),
        "already_landed",
        hour(-2),
        json!({"tip":A}),
    );
    f.publication(
        f.project,
        "rsi",
        A,
        -1,
        "settled by restart reconcile after ancestry check",
    );
    let coverage = f.coverage();
    assert_eq!(spans(&coverage), [168, 0, 0, 0]);
    assert_eq!(coverage.reasons, []);
    assert_eq!(coverage.proofs[0].source, Source::QueueEvent(receipt));
}

#[test]
fn conflicting_confirmation_time_does_not_choose_by_enqueue_order() {
    let mut f = Fixture::new();
    let a = f.publish(A, -2);
    f.pass(&a, A, -1, Uuid::new_v4());
    f.publication(
        f.project,
        "rsi",
        A,
        -1,
        "gate_timing=bisect_rounds=1\nalready_on_rolling",
    );
    f.publish(B, 48);
    f.publish(C, 48);
    let later = f.publish(B, 96);
    f.pass(&later, B, 96, Uuid::new_v4());
    let coverage = f.coverage();
    assert_eq!(spans(&coverage), [72, 0, 0, 96]);
    assert_eq!(
        coverage.reasons,
        [Gap::OpeningTipUnknown, Gap::PublicationHistory]
    );
}

#[test]
fn missing_and_future_time_keep_the_full_denominator() {
    let mut f = Fixture::new();
    let empty = f.coverage();
    assert_eq!(spans(&empty), [0, 0, 0, 168]);
    assert_eq!(
        empty.reasons,
        [Gap::OpeningTipUnknown, Gap::NoVerifiedVerdict]
    );
    let a = f.publish(A, 0);
    f.pass(&a, A, 0, Uuid::new_v4());
    let future = read(&mut f.store.conn, f.project, hour(0), hour(168), hour(166));
    assert_eq!(spans(&future), [166, 0, 0, 2]);
    assert_eq!(future.reasons, [Gap::FutureWindow]);
}

#[test]
fn publication_seek_is_indexed_and_sparse_seed_work_is_interruptible() {
    let mut f = Fixture::new();
    let plan = f
        .store
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {SEED_SQL}"))
        .unwrap()
        .query_map(params![f.project.to_string(), timestamp(hour(0))], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|line| line.contains("rolling_queue_settled_project_finished"))
    );
    for n in 1..256 {
        f.publication(f.project, "rsi", A, n, "");
    }
    let err = read_evidence(
        &mut f.store.conn,
        f.project,
        hour(0),
        hour(168),
        PROGRESS_STEPS,
    )
    .err()
    .expect("sparse seed exceeded its SQL budget");
    assert_eq!(err.reason(), Gap::SqlBudget);
    let count: i64 = f
        .store
        .conn
        .query_row(
            "SELECT count(*) FROM rolling_queue_entries WHERE gate='rsi'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 255);
    assert!(f.store.conn.is_autocommit());
}

#[test]
fn opening_tip_seek_handles_large_publication_history_within_budget() {
    let mut f = Fixture::new();
    let expected = timestamp(hour(-1));
    f.store
        .conn
        .execute(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<100000)
         INSERT INTO rolling_queue_entries(id,project_id,repo_path,source_commit,source_session_id,
             binding,hot_files_json,test_filters_json,state,outcome_json,idempotency_key,
             enqueued_at,finished_at,row_version,gate)
         SELECT printf('00000000-0000-4000-8000-%012x',x),?1,'/tmp/repo',?2,?1,'unbound','[]','[]',
             'published','{}',printf('history-%d',x),?3,?3,1,'rsi' FROM n",
            params![f.project.to_string(), A, expected],
        )
        .unwrap();
    let budget = SqlBudget::arm(&mut f.store.conn, VM_LIMIT).unwrap();
    let found: Option<String> = budget
        .0
        .query_row(
            SEED_SQL,
            params![f.project.to_string(), timestamp(hour(0))],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(found.as_deref(), Some(expected.as_str()));
}

#[test]
fn row_cap_returns_unknown_without_using_a_truncated_timeline() {
    let f = Fixture::new();
    f.store
        .conn
        .execute_batch(
            "CREATE TABLE sample (id INTEGER);
        WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<4097)
        INSERT INTO sample SELECT n FROM ids;",
        )
        .unwrap();
    let error = read_rows(
        &f.store.conn,
        "SELECT id FROM sample ORDER BY id LIMIT ?1",
        [ROW_LIMIT + 1],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_err();
    assert_eq!(error.reason(), Gap::RowLimit);
    assert_eq!(spans(&unavailable(Gap::RowLimit)), [0, 0, 0, 168]);
}
