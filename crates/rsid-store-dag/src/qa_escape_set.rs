//! #6645 item 2: the QA escape set. Every test a full-library QA run failed
//! in the last [`QA_ESCAPE_LOOKBACK_DAYS`] days runs by exact name in every
//! merge-queue gate until QA has been green on it for [`QA_ESCAPE_GREEN_DAYS`]
//! days. Membership comes only from the durable `bounded_qa_finished`
//! receipts (one per covered landing, so one run is deduplicated by its job);
//! nothing is maintained by hand. A receipt the read cannot interpret is an
//! error, never a smaller set: the queue then widens the gate (fail closed).
//!
//! Moved out of `rsid-store` like the other store domains of this crate: the
//! read issues SQL against the core's queue tables and never writes.

use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// How far back a QA failure makes a test a member.
pub const QA_ESCAPE_LOOKBACK_DAYS: i64 = 30;
/// A member leaves once a QA run that ran tests finished this many days after
/// its newest failure.
pub const QA_ESCAPE_GREEN_DAYS: i64 = 14;
/// Most names one gate adds; the rest are reported (`members` above the cap).
pub const QA_ESCAPE_CAP: usize = 60;

/// Every `bounded_qa_finished` receipt of the project of queue entry `?1`
/// (NULL: every project; an entry without a project reads the receipts of the
/// entries without one) since `?2`. Several landings share one run; the caller deduplicates by job.
const QA_ESCAPE_RUNS_SQL: &str =
    "SELECT COALESCE(json_extract(e.detail_json,'$.job_id'), e.at), e.at,
            COALESCE(json_extract(e.detail_json,'$.passed'),0),
            json_extract(e.detail_json,'$.failing_tests'),
            json_extract(e.detail_json,'$.failing_tests_total'),
            json_extract(e.detail_json,'$.terminal')
     FROM rolling_queue_events e JOIN rolling_queue_entries q ON q.id=e.entry_id
     WHERE e.kind='bounded_qa_finished' AND e.at >= ?2
       AND (?1 IS NULL OR q.project_id IS
            (SELECT p.project_id FROM rolling_queue_entries p WHERE p.id=?1))
     ORDER BY e.id";

/// One finished full-library QA run, as its receipt recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QaRunRecord {
    pub at: DateTime<Utc>,
    pub passed: bool,
    /// The failing test names the receipt stores (at most 50).
    pub failing_tests: Vec<String>,
    /// How many tests failed (the job result's omitted failures included,
    /// #6739); above `failing_tests.len()` the list is cut.
    pub failing_tests_total: usize,
    /// #6739: the run's tests ran to the end (receipt `terminal: finished`).
    /// A timed-out, cancelled or interrupted run did not. A receipt written
    /// before #6739 has no `terminal`: only a passed one counts as finished
    /// (passing needs a succeeded job), a red one never does.
    pub finished: bool,
}

impl QaRunRecord {
    /// Whether the run proves every test it did not name green: it finished,
    /// and it passed or names all of its failures. A red run with no named
    /// failure (a build or coverage failure), a cut list, or a run that was
    /// stopped early (its timeout, a cancel) proves nothing (#6739).
    fn proves_unnamed_green(&self) -> bool {
        self.finished
            && (self.passed
                || (!self.failing_tests.is_empty()
                    && self.failing_tests.len() >= self.failing_tests_total))
    }
}

/// The receipt's `terminal` value of a run that finished (#6739).
const TERMINAL_FINISHED: &str =
    rsid_store::store::rolling_queue::BoundedQaTerminal::Finished.as_str();

/// The escape set at one instant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QaEscapeSet {
    /// Exact libtest names to run, newest failure first, at most
    /// [`QA_ESCAPE_CAP`].
    pub tests: Vec<String>,
    /// Every member before the cap (`tests.len()` unless over the cap).
    pub members: usize,
    /// Failing names that are not a Rust test path (a Python unittest id or an
    /// old nextest outcome line): no exact Rust filter can name them.
    pub not_rust_names: Vec<String>,
}

/// Whether `name` is a libtest path (`a::b::c`, ASCII identifier segments).
fn is_rust_test_path(name: &str) -> bool {
    name.split("::").all(|segment| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The escape set of `runs` at `now` (the pure rule; [`Store::qa_escape_set`]
/// reads the runs).
pub fn qa_escape_set_from_runs(runs: &[QaRunRecord], now: DateTime<Utc>) -> QaEscapeSet {
    let cutoff = now - chrono::Duration::days(QA_ESCAPE_LOOKBACK_DAYS);
    let runs: Vec<&QaRunRecord> = runs.iter().filter(|run| run.at >= cutoff).collect();
    // Newest failure and failing-run count per name.
    let mut failed: BTreeMap<&str, (DateTime<Utc>, usize)> = BTreeMap::new();
    let mut not_rust = BTreeSet::new();
    for run in &runs {
        for name in &run.failing_tests {
            if !is_rust_test_path(name) {
                not_rust.insert(name.clone());
                continue;
            }
            let slot = failed.entry(name.as_str()).or_insert((run.at, 0));
            slot.0 = slot.0.max(run.at);
            slot.1 += 1;
        }
    }
    let green = chrono::Duration::days(QA_ESCAPE_GREEN_DAYS);
    let mut members: Vec<(&str, DateTime<Utc>, usize)> = failed
        .into_iter()
        .filter(|(_, (last, _))| {
            !runs
                .iter()
                .any(|run| run.at >= *last + green && run.proves_unnamed_green())
        })
        .map(|(name, (last, count))| (name, last, count))
        .collect();
    members.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(b.0)));
    QaEscapeSet {
        members: members.len(),
        tests: members
            .into_iter()
            .take(QA_ESCAPE_CAP)
            .map(|(name, _, _)| name.to_owned())
            .collect(),
        not_rust_names: not_rust.into_iter().collect(),
    }
}

/// #6734: [`QA_ESCAPE_RUNS_SQL`] for the project of session `?1` (a worker's
/// `scoped_test` job has an owner session, not a queue entry).
const QA_ESCAPE_SESSION_RUNS_SQL: &str =
    "SELECT COALESCE(json_extract(e.detail_json,'$.job_id'), e.at), e.at,
            COALESCE(json_extract(e.detail_json,'$.passed'),0),
            json_extract(e.detail_json,'$.failing_tests'),
            json_extract(e.detail_json,'$.failing_tests_total'),
            json_extract(e.detail_json,'$.terminal')
     FROM rolling_queue_events e JOIN rolling_queue_entries q ON q.id=e.entry_id
     WHERE e.kind='bounded_qa_finished' AND e.at >= ?2
       AND q.project_id IS (SELECT s.project_id FROM sessions s WHERE s.id=?1)
     ORDER BY e.id";

/// The QA runs `sql` selects for `scope` (`?1`) since the lookback cutoff.
fn read_runs(
    conn: &rusqlite::Connection,
    sql: &str,
    scope: Option<String>,
    now: DateTime<Utc>,
) -> Result<Vec<QaRunRecord>> {
    let cutoff = (now - chrono::Duration::days(QA_ESCAPE_LOOKBACK_DAYS))
        .to_rfc3339_opts(SecondsFormat::Nanos, true);
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(params![scope, cutoff], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut seen = BTreeSet::new();
    let mut runs = Vec::new();
    for row in rows {
        let (job, at, passed, failing, total, terminal) = row?;
        if !seen.insert(job) {
            continue;
        }
        let broken = |what: &str| {
            DaemonError::Store(format!(
                "QA escape set: bounded_qa_finished receipt at {at} has {what}"
            ))
        };
        let at_time = DateTime::parse_from_rfc3339(&at)
            .map_err(|_| broken("an unreadable time"))?
            .with_timezone(&Utc);
        let failing_tests: Vec<String> = match failing {
            None => Vec::new(),
            Some(json) => serde_json::from_str(&json)
                .map_err(|_| broken("failing_tests that are not a list of names"))?,
        };
        let failing_tests_total = match total {
            None => failing_tests.len(),
            Some(total) => {
                usize::try_from(total).map_err(|_| broken("a negative failing_tests_total"))?
            }
        };
        let passed = passed != 0;
        runs.push(QaRunRecord {
            at: at_time,
            passed,
            failing_tests,
            failing_tests_total,
            finished: terminal.map_or(passed, |terminal| terminal == TERMINAL_FINISHED),
        });
    }
    Ok(runs)
}

#[rsid_store_ext::store_ext(QaEscapeSetStore)]
impl Store {
    /// The QA escape set at `now` of the project queue entry `entry` belongs to
    /// (every project when `None`).
    /// An unreadable receipt is an error: the caller widens the gate.
    pub fn qa_escape_set(&self, entry: Option<Uuid>, now: DateTime<Utc>) -> Result<QaEscapeSet> {
        let runs = read_runs(
            &self.conn,
            QA_ESCAPE_RUNS_SQL,
            entry.map(|entry| entry.to_string()),
            now,
        )?;
        Ok(qa_escape_set_from_runs(&runs, now))
    }

    /// #6734: the QA escape set at `now` of the project session `session`
    /// belongs to, for that session's `scoped_test` jobs. An unreadable
    /// receipt is an error: the run then reports the set unavailable.
    pub fn qa_escape_set_for_session(
        &self,
        session: Uuid,
        now: DateTime<Utc>,
    ) -> Result<QaEscapeSet> {
        let runs = read_runs(
            &self.conn,
            QA_ESCAPE_SESSION_RUNS_SQL,
            Some(session.to_string()),
            now,
        )?;
        Ok(qa_escape_set_from_runs(&runs, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::BoundedQaStore;
    use rsi_common::rolling_queue::{
        RollingQueueBinding, RollingQueueEntryState, RollingQueueOutcome,
    };
    use rsid_store::store::rolling_queue::{BoundedQaLanding, BoundedQaRun, NewQueueEntry};

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-10T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn days(n: i64) -> chrono::Duration {
        chrono::Duration::days(n)
    }

    fn run(days_ago: i64, passed: bool, failing: &[&str]) -> QaRunRecord {
        QaRunRecord {
            at: fixed_now() - days(days_ago),
            passed,
            failing_tests: failing.iter().map(|name| (*name).to_owned()).collect(),
            failing_tests_total: failing.len(),
            finished: true,
        }
    }

    /// The Issue's two cases: a red from 10 days ago is a member; a red from
    /// 20 days ago that QA has run green for 15 days since is not.
    #[test]
    fn a_recent_qa_red_is_a_member_and_one_green_for_fourteen_days_leaves() {
        let runs = [
            run(20, false, &["old::tests::red"]),
            run(10, false, &["new::tests::red"]),
            run(5, true, &[]),
        ];
        let set = qa_escape_set_from_runs(&runs, fixed_now());
        assert_eq!(set.tests, ["new::tests::red"]);
        assert_eq!(set.members, 1);
    }

    /// Fourteen days without a failure is not enough on its own: QA must have
    /// run tests green that late. A red run with no named failure (a build
    /// failure) or a cut failure list proves nothing; a red run that names
    /// all of its other failures does.
    #[test]
    fn only_a_run_that_ran_the_test_green_late_enough_retires_it() {
        let now = fixed_now();
        let red = run(20, false, &["a::red"]);
        assert_eq!(
            qa_escape_set_from_runs(&[red.clone()], now).tests,
            ["a::red"]
        );
        let early = run(10, true, &[]);
        assert_eq!(
            qa_escape_set_from_runs(&[red.clone(), early], now).tests,
            ["a::red"]
        );
        let build_failed = run(2, false, &[]);
        let mut cut = run(1, false, &["b::red"]);
        cut.failing_tests_total = 80;
        assert_eq!(
            qa_escape_set_from_runs(&[red.clone(), build_failed, cut], now).tests,
            ["b::red", "a::red"]
        );
        let other_red = run(3, false, &["c::red"]);
        assert_eq!(
            qa_escape_set_from_runs(&[red, other_red], now).tests,
            ["c::red"]
        );
    }

    /// #6739: a run its timeout (or a cancel) stopped proves nothing, even
    /// when the few failures it reported are a complete-looking list; a
    /// stopped run that "passed" proves nothing either.
    #[test]
    fn a_run_that_did_not_finish_never_retires_a_member_6739() {
        let now = fixed_now();
        let red = run(20, false, &["a::red"]);
        let mut timed_out = run(1, false, &["b::red", "c::red"]);
        timed_out.finished = false;
        assert_eq!(
            qa_escape_set_from_runs(&[red.clone(), timed_out], now).tests,
            ["b::red", "c::red", "a::red"]
        );
        let mut stopped_green = run(1, true, &[]);
        stopped_green.finished = false;
        assert_eq!(
            qa_escape_set_from_runs(&[red, stopped_green], now).tests,
            ["a::red"]
        );
    }

    /// Failures older than the lookback are not read; non-Rust names are
    /// reported, not run; over the cap the newest failures are kept and the
    /// member count says how many there were.
    #[test]
    fn the_set_is_bounded_newest_first_and_names_only_rust_tests() {
        let mut runs = vec![
            run(31, false, &["ancient::red"]),
            run(
                2,
                false,
                &[
                    "scripts.tests.test_x.Case.test_y",
                    "_5814/8223_ rsid::bin/rsid tests::x",
                ],
            ),
        ];
        for index in 0..QA_ESCAPE_CAP + 5 {
            let name = format!("m::t{index:03}");
            let mut red = run(12, false, &[name.as_str()]);
            red.at += chrono::Duration::minutes(i64::try_from(index).unwrap());
            runs.push(red);
        }
        let set = qa_escape_set_from_runs(&runs, fixed_now());
        assert_eq!(set.members, QA_ESCAPE_CAP + 5);
        assert_eq!(set.tests.len(), QA_ESCAPE_CAP);
        assert_eq!(set.tests[0], format!("m::t{:03}", QA_ESCAPE_CAP + 4));
        assert_eq!(
            set.not_rust_names,
            [
                "_5814/8223_ rsid::bin/rsid tests::x",
                "scripts.tests.test_x.Case.test_y"
            ]
        );
    }

    /// Three published landings of a new project, one batch.
    fn landings(store: &Store) -> Vec<BoundedQaLanding> {
        let now = fixed_now();
        let project = Uuid::new_v4();
        store
            .insert_project(&rsi_common::types::Project {
                id: project,
                name: "qa-escape-fixture".into(),
                path: None,
                description: None,
                color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        for (index, source) in ['a', 'b', 'c'].into_iter().enumerate() {
            let new = NewQueueEntry {
                project_id: Some(project),
                repo_path: "/tmp/qa-escape-repo".into(),
                source_commit: source.to_string().repeat(40),
                source_session_id: Uuid::new_v4(),
                owner_epic_id: None,
                binding: RollingQueueBinding::Unbound,
                work_key: None,
                migration_version: None,
                hot_files: vec![],
                test_filters: vec![],
                fixes_tests: Vec::new(),
                idempotency_key: format!("source-{index}"),
            };
            store.enqueue_rolling_queue_source(&new, now).unwrap();
        }
        let batch = store.claim_rolling_queue_batch(now, 3).unwrap().unwrap();
        let outcomes: Vec<_> = batch
            .entries
            .iter()
            .map(|entry| {
                let outcome = RollingQueueOutcome {
                    landed_sha: Some("d".repeat(40)),
                    detail: Some("gate_timing=selection=bounded selected=400 reached=7613".into()),
                    ..Default::default()
                };
                (entry.id, RollingQueueEntryState::Published, outcome)
            })
            .collect();
        store.settle_rolling_queue_entries(&outcomes, now).unwrap();
        store.bounded_qa_landings().unwrap()
    }

    /// The set is read from the real QA receipts: a red 10 days ago is a
    /// member, a red 20 days ago that a run 15 days later proved green is not,
    /// and an entry of another project (here: none) does not read them.
    #[test]
    fn the_qa_escape_set_reads_the_bounded_qa_receipts_6645() {
        let store = Store::open_in_memory().unwrap();
        let work = landings(&store);
        assert_eq!(work.len(), 3);
        let now = fixed_now();
        let sha = "e".repeat(40);
        let red = |name: &str| BoundedQaRun {
            exit_code: Some(100),
            failing_tests: vec![name.to_owned()],
            ..Default::default()
        };
        let finish = |landing: &[BoundedQaLanding], passed, run: &BoundedQaRun, at| {
            store
                .finish_bounded_qa(landing, Uuid::new_v4(), &sha, passed, run, None, at)
                .unwrap();
        };
        finish(&work[..1], false, &red("old::tests::red"), now - days(20));
        finish(
            &work[1..2],
            false,
            &red("recent::tests::red"),
            now - days(10),
        );
        finish(&work[2..], true, &BoundedQaRun::default(), now - days(5));
        let set = store.qa_escape_set(Some(work[2].entry.id), now).unwrap();
        assert_eq!(set.tests, ["recent::tests::red"]);
        assert_eq!(set.members, 1);
        assert_eq!(store.qa_escape_set(None, now).unwrap(), set);
        assert_eq!(
            store.qa_escape_set(Some(Uuid::new_v4()), now).unwrap(),
            QaEscapeSet::default()
        );
    }

    /// #6734: a worker's scoped_test reads the set of its owner session's
    /// project; a session of another project reads none of it.
    #[test]
    fn a_session_reads_the_escape_set_of_its_project_6734() {
        let store = Store::open_in_memory().unwrap();
        let work = landings(&store);
        let now = fixed_now();
        let red = BoundedQaRun {
            exit_code: Some(100),
            failing_tests: vec!["recent::tests::red".to_owned()],
            ..Default::default()
        };
        store
            .finish_bounded_qa(
                &work[..1],
                Uuid::new_v4(),
                &"e".repeat(40),
                false,
                &red,
                None,
                now - days(3),
            )
            .unwrap();
        let worker = rsid_store::test_support::make_test_session();
        store.insert_session(&worker).unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET project_id=(SELECT project_id FROM rolling_queue_entries LIMIT 1) WHERE id=?1",
                params![worker.id.to_string()],
            )
            .unwrap();
        let set = store.qa_escape_set_for_session(worker.id, now).unwrap();
        assert_eq!(set.tests, ["recent::tests::red"]);
        assert_eq!(
            set,
            store.qa_escape_set(Some(work[0].entry.id), now).unwrap()
        );
        let mut stranger = rsid_store::test_support::make_test_session();
        stranger.id = Uuid::new_v4();
        stranger.project_id = None;
        store.insert_session(&stranger).unwrap();
        assert_eq!(
            store.qa_escape_set_for_session(stranger.id, now).unwrap(),
            QaEscapeSet::default()
        );
    }

    /// A receipt the read cannot interpret fails the read; it never yields a
    /// smaller set (the queue then widens the gate).
    #[test]
    fn a_broken_qa_receipt_fails_the_escape_set_read_6645() {
        let store = Store::open_in_memory().unwrap();
        let work = landings(&store);
        let now = fixed_now();
        store
            .conn
            .execute(
                "INSERT INTO rolling_queue_events(batch_id, kind, entry_id, detail_json, at)
                 VALUES (?1, 'bounded_qa_finished', ?2, ?3, ?4)",
                params![
                    work[0].batch_id.to_string(),
                    work[0].entry.id.to_string(),
                    r#"{"job_id":"j","passed":false,"failing_tests":"not a list"}"#,
                    now.to_rfc3339_opts(SecondsFormat::Nanos, true),
                ],
            )
            .unwrap();
        let error = store
            .qa_escape_set(Some(work[1].entry.id), now)
            .unwrap_err();
        assert!(error.to_string().contains("failing_tests"), "{error}");
    }

    /// The receipt of one QA run on `landing`, as the store recorded it.
    fn receipt(store: &Store, landing: &BoundedQaLanding) -> serde_json::Value {
        let detail: String = store
            .conn
            .query_row(
                "SELECT detail_json FROM rolling_queue_events
                 WHERE kind='bounded_qa_finished' AND entry_id=?1",
                [landing.entry.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&detail).unwrap()
    }

    /// #6739, through the real receipts: a member whose newest failure is 20
    /// days old stays when the only later runs are one whose job result cut
    /// its failure list and one its timeout stopped (a few named failures
    /// each), and when a receipt from before #6739 (no `terminal`) is red.
    #[test]
    fn a_cut_or_timed_out_qa_run_leaves_a_stale_member_in_the_set_6739() {
        use rsid_store::store::rolling_queue::BoundedQaTerminal;
        let store = Store::open_in_memory().unwrap();
        let work = landings(&store);
        let now = fixed_now();
        let sha = "e".repeat(40);
        let finish = |landing: &[BoundedQaLanding], run: &BoundedQaRun, at| {
            store
                .finish_bounded_qa(landing, Uuid::new_v4(), &sha, false, run, None, at)
                .unwrap();
        };
        let member = BoundedQaRun {
            exit_code: Some(100),
            failing_tests: vec!["stale::tests::red".to_owned()],
            terminal: Some(BoundedQaTerminal::Finished),
            ..Default::default()
        };
        finish(&work[..1], &member, now - days(20));
        let cut = BoundedQaRun {
            exit_code: Some(100),
            failing_tests: vec!["cut::tests::red".to_owned()],
            failing_tests_omitted: 3,
            terminal: Some(BoundedQaTerminal::Finished),
            ..Default::default()
        };
        finish(&work[1..2], &cut, now - days(1));
        let timed_out = BoundedQaRun {
            exit_code: None,
            failing_tests: vec!["slow::tests::a".to_owned(), "slow::tests::b".to_owned()],
            terminal: Some(BoundedQaTerminal::TimedOut),
            ..Default::default()
        };
        finish(&work[2..], &timed_out, now - days(1));
        let recorded = receipt(&store, &work[1]);
        assert_eq!(recorded["failing_tests_omitted"], 3);
        assert_eq!(recorded["failing_tests_total"], 4);
        assert_eq!(recorded["terminal"], "finished");
        assert_eq!(receipt(&store, &work[2])["terminal"], "timed_out");
        store
            .conn
            .execute(
                "INSERT INTO rolling_queue_events(batch_id, kind, entry_id, detail_json, at)
                 VALUES (?1, 'bounded_qa_finished', ?2, ?3, ?4)",
                params![
                    work[0].batch_id.to_string(),
                    work[0].entry.id.to_string(),
                    r#"{"job_id":"legacy","passed":false,"failing_tests":["old::red"],"failing_tests_total":1}"#,
                    (now - days(1)).to_rfc3339_opts(SecondsFormat::Nanos, true),
                ],
            )
            .unwrap();
        let set = store.qa_escape_set(Some(work[0].entry.id), now).unwrap();
        assert_eq!(set.members, 5, "{set:?}");
        assert!(
            set.tests.iter().any(|name| name == "stale::tests::red"),
            "{set:?}"
        );
    }

    /// #6739: a run that finished and names every failure still retires a
    /// member whose newest failure is 14 or more days older, and so does a
    /// passed receipt from before #6739.
    #[test]
    fn a_finished_complete_qa_run_still_retires_a_stale_member_6739() {
        use rsid_store::store::rolling_queue::BoundedQaTerminal;
        let now = fixed_now();
        let sha = "e".repeat(40);
        let red = |name: &str| BoundedQaRun {
            exit_code: Some(100),
            failing_tests: vec![name.to_owned()],
            terminal: Some(BoundedQaTerminal::Finished),
            ..Default::default()
        };
        let finish = |store: &Store, landing: &[BoundedQaLanding], run: &BoundedQaRun, at| {
            store
                .finish_bounded_qa(landing, Uuid::new_v4(), &sha, false, run, None, at)
                .unwrap();
        };
        let store = Store::open_in_memory().unwrap();
        let work = landings(&store);
        finish(
            &store,
            &work[..1],
            &red("stale::tests::red"),
            now - days(20),
        );
        finish(
            &store,
            &work[1..2],
            &red("fresh::tests::red"),
            now - days(1),
        );
        let set = store.qa_escape_set(Some(work[0].entry.id), now).unwrap();
        assert_eq!(set.tests, ["fresh::tests::red"]);

        let store = Store::open_in_memory().unwrap();
        let work = landings(&store);
        finish(
            &store,
            &work[..1],
            &red("stale::tests::red"),
            now - days(20),
        );
        store
            .conn
            .execute(
                "INSERT INTO rolling_queue_events(batch_id, kind, entry_id, detail_json, at)
                 VALUES (?1, 'bounded_qa_finished', ?2, ?3, ?4)",
                params![
                    work[1].batch_id.to_string(),
                    work[1].entry.id.to_string(),
                    r#"{"job_id":"legacy","passed":true,"failing_tests":[],"failing_tests_total":0}"#,
                    (now - days(5)).to_rfc3339_opts(SecondsFormat::Nanos, true),
                ],
            )
            .unwrap();
        let set = store.qa_escape_set(Some(work[0].entry.id), now).unwrap();
        assert_eq!(set, QaEscapeSet::default());
    }
}
