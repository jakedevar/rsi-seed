use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

// Exact SQL from 609f018113^, before the ancestry-driven Q02 repair.
const HISTORICAL_SQL: &str = r#"WITH RECURSIVE up(id) AS (
                 SELECT ?1 UNION SELECT ?2 WHERE ?2 IS NOT NULL
                 UNION SELECT s.parent_id FROM sessions s JOIN up ON s.id=up.id WHERE s.parent_id IS NOT NULL
                 UNION SELECT s.continued_from FROM sessions s JOIN up ON s.id=up.id WHERE s.continued_from IS NOT NULL
                 LIMIT 129)
             SELECT (SELECT COUNT(*) FROM up), json_extract(o.payload_json,'$.issue_binding.ticket_budget')
             FROM up JOIN harness_manager_v2_operations o ON o.target_session_id=up.id
             WHERE o.kind='lifecycle_action' AND json_extract(o.payload_json,'$.issue_binding.ticket_budget') IS NOT NULL
             UNION ALL
             SELECT (SELECT COUNT(*) FROM up), json_extract(o.payload_json,'$.issue_binding.ticket_budget')
             FROM up JOIN topology_node_attempts a ON a.session_id=up.id
             JOIN topology_executions x ON x.id=a.execution_id
             JOIN issues i ON i.project_id=x.project_id AND i.display_number=json_extract(x.input_json,'$.issue.display_number')
             JOIN harness_manager_v2_operations o ON o.project_id=i.project_id
               AND json_extract(o.payload_json,'$.issue_binding.issue_id')=i.id
             WHERE o.kind='lifecycle_action' AND json_extract(o.payload_json,'$.issue_binding.ticket_budget') IS NOT NULL
             UNION ALL SELECT (SELECT COUNT(*) FROM up), NULL"#;

// Measured at populations 128/512, without/with ANALYZE: the production call
// needs 305..376 progress steps including prepare. 10,000 gives >26x headroom
// while rejecting the historical no-statistics join (460,481/7,345,985).
// VM work, never elapsed time, determines the verdict.
const STEP_CEILING: u64 = 10_000;
const QUANTUM: u64 = 1;

// Write directly so successful ordinary test jobs retain calibration evidence
// even when libtest captures println/eprintln output.
macro_rules! report {
    ($($arg:tt)*) => {{
        use std::io::Write;
        writeln!(std::io::stderr().lock(), $($arg)*).unwrap();
    }};
}

/// Owns the handler only on this isolated in-memory fixture. Removal also runs
/// during unwinding; it cannot leave a callback installed after a failed check.
struct WorkMeter<'a> {
    store: &'a mut Store,
    steps: Arc<AtomicU64>,
}

impl<'a> WorkMeter<'a> {
    fn new(store: &'a mut Store, limit: u64) -> Self {
        let steps = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&steps);
        store
            .conn
            .progress_handler(
                QUANTUM as i32,
                Some(move || counter.fetch_add(QUANTUM, Ordering::Relaxed) + QUANTUM >= limit),
            )
            .unwrap();
        Self { store, steps }
    }

    fn steps(&self) -> u64 {
        self.steps.load(Ordering::Relaxed)
    }

    fn within_budget(&self) -> bool {
        // Conservative allowance for the incomplete final callback quantum.
        self.steps() + QUANTUM <= STEP_CEILING
    }
}

impl std::ops::Deref for WorkMeter<'_> {
    type Target = Store;

    fn deref(&self) -> &Store {
        self.store
    }
}

impl Drop for WorkMeter<'_> {
    fn drop(&mut self) {
        self.store
            .conn
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
    }
}

fn id(n: usize) -> Uuid {
    Uuid::from_u128(n as u128)
}

/// Same-project skew matters: the old join can revisit every lifecycle payload
/// for each unrelated attempt. Uniform noise in separate projects hides this.
fn fixture(population: usize) -> (Store, Uuid, Vec<TicketBudget>) {
    let store = Store::open_in_memory().unwrap();
    let now = "2026-10-30T00:00:00.000000000Z";
    let mut session = rsid_store::test_support::make_test_session();
    session.created_at = now.parse().unwrap();
    session.updated_at = session.created_at;
    let project = session.project_id.unwrap().to_string();
    let tx = store.conn.unchecked_transaction().unwrap();
    // Leaf -> parent and leaf -> rotation predecessor exercise both walk edges.
    for n in (1..=population + 3).rev() {
        session.id = id(n);
        session.parent_id = (n == 1).then(|| id(2));
        session.continued_from = (n == 1).then(|| id(3));
        store.insert_session(&session).unwrap();
    }
    let expected = vec![
        TicketBudget {
            issue_id: id(100_001),
            limit_micro_usd: 1_000_000,
        },
        TicketBudget {
            issue_id: id(100_002),
            limit_micro_usd: 2_000_000,
        },
    ];
    {
        let mut issue = tx
            .prepare(
                "INSERT INTO issues(id,project_id,display_number,title,created_at,updated_at)
            VALUES(?1,?2,?3,'synthetic Q02',?4,?4)",
            )
            .unwrap();
        let mut execution = tx.prepare("INSERT INTO topology_executions(id,topology_name_snapshot,
            workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,
            base_commit,custody_plan_json,status,input_json,created_at,updated_at)
            VALUES(?1,'Q02','synthetic','{}','synthetic',?2,'operator','/synthetic',
                'synthetic','{}','succeeded',json_object('issue',json_object('display_number',?3,'project_id',?2)),?4,?4)").unwrap();
        let mut attempt = tx.prepare("INSERT INTO topology_node_attempts(id,execution_id,node_id,
            iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
            VALUES(?1,?2,?1,0,1,'session','succeeded',?1,?3,'{}',?4,?4)").unwrap();
        let mut operation = tx
            .prepare(
                "INSERT INTO harness_manager_v2_operations(id,project_id,
            manager_session_id,scope_version,policy_version,idempotency_key,fingerprint,kind,
            target_session_id,payload_json,state,not_before,created_at,updated_at)
            VALUES(?1,?2,?3,1,0,?1,'synthetic','lifecycle_action',?4,?5,'queued',?6,?6,?6)",
            )
            .unwrap();
        for n in 1..=population {
            let issue_id = id(100_000 + n);
            issue
                .execute(params![issue_id.to_string(), project, n, now])
                .unwrap();
            execution
                .execute(params![id(200_000 + n).to_string(), project, n, now])
                .unwrap();
            // Only one attempt belongs to the measured ancestry. The rest all
            // share one unrelated execution, making that join very unselective.
            attempt
                .execute(params![
                    id(300_000 + n).to_string(),
                    id(200_000 + if n == 1 { 1 } else { 2 }).to_string(),
                    id(if n == 1 { 3 } else { n + 3 }).to_string(),
                    now
                ])
                .unwrap();
            let budget = TicketBudget {
                issue_id,
                limit_micro_usd: n as u64 * 1_000_000,
            };
            let payload =
                serde_json::json!({"issue_binding": {"issue_id":issue_id,"ticket_budget":budget}})
                    .to_string();
            operation
                .execute(params![
                    id(400_000 + n).to_string(),
                    project,
                    id(2).to_string(),
                    (n == 2).then(|| id(2).to_string()),
                    payload,
                    now
                ])
                .unwrap();
        }
    }
    tx.commit().unwrap();
    (store, id(1), expected)
}

#[test]
fn session_ticket_budgets_actual_call_has_bounded_work_at_scale() {
    for population in [128, 512] {
        let setup = Instant::now();
        let (mut store, leaf, expected) = fixture(population);
        report!("Q02 population={population} setup={:?}", setup.elapsed());
        for analyzed in [false, true] {
            if analyzed {
                let start = Instant::now();
                store.conn.execute_batch("ANALYZE").unwrap();
                report!("Q02 population={population} analyze={:?}", start.elapsed());
            }
            for parent in [None, Some(leaf)] {
                let start = Instant::now();
                let meter = WorkMeter::new(&mut store, STEP_CEILING);
                let budgets = meter.session_ticket_budgets(
                    if parent.is_some() { id(999_999) } else { leaf },
                    parent,
                );
                report!(
                    "Q02 population={population} analyzed={analyzed} parent={} actual_steps={} elapsed={:?}",
                    parent.is_some(),
                    meter.steps(),
                    start.elapsed()
                );
                assert!(
                    meter.within_budget(),
                    "Q02 VM-step budget exceeded: {} >= {STEP_CEILING}; {budgets:?}",
                    meter.steps()
                );
                assert_eq!(budgets.unwrap(), expected);
            }
            let start = Instant::now();
            // Drain for full calibration counts, with a separate generous safety
            // interruption. The verdict uses exactly the actual-call checker.
            let meter = WorkMeter::new(&mut store, 100_000_000);
            let mut stmt = meter.conn.prepare(HISTORICAL_SQL).unwrap();
            let rows = stmt
                .query_map(params![leaf.to_string(), Option::<String>::None], |r| {
                    Ok((r.get::<_, u64>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            let exact = stmt.get_status(rusqlite::StatementStatus::VmStep);
            report!(
                "Q02 population={population} analyzed={analyzed} historical_steps={exact} metered={} elapsed={:?} rejected={}",
                meter.steps(),
                start.elapsed(),
                !meter.within_budget()
            );
            assert_eq!(rows.len(), 3);
            assert!(rows.iter().all(|(ancestry, _)| *ancestry == 3));
            let mut historical_budgets: Vec<TicketBudget> = rows
                .into_iter()
                .filter_map(|(_, budget)| budget)
                .map(|budget| serde_json::from_str(&budget).unwrap())
                .collect();
            historical_budgets.sort_by_key(|budget| budget.issue_id);
            assert_eq!(historical_budgets, expected);
            if !analyzed {
                assert!(
                    !meter.within_budget(),
                    "historical SQL stayed cheap; improve the fixture distribution"
                );
            }
        }
    }
}
