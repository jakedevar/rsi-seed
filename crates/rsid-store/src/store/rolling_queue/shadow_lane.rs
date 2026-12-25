//! #8521: the chain claim in shadow: a batch row that names its parent batch and holds no entry.

use super::*;
use rsi_common::rolling_queue::RollingShadowCoverageV1;
use rsi_common::rolling_queue::gate_chain::{SHADOW_VERDICT_EVENT, VERDICT_GREEN, VERDICT_RED};

pub const SHADOW_CLAIMED_EVENT: &str = "shadow_claimed";

#[derive(Debug, Clone)]
pub struct ShadowParent {
    pub batch_id: Uuid,
    pub entries: Vec<RollingQueueEntryV1>,
    pub repo_paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ShadowBatch {
    pub batch_id: Uuid,
    pub parent_batch_id: Uuid,
    pub entries: Vec<RollingQueueEntryV1>,
    pub repo_paths: Vec<String>,
}

const PARENT_STATE_SQL: &str =
    "SELECT state, speculative_of_batch_id FROM rolling_queue_batches WHERE id=?1";
const SHADOWED_SQL: &str = "SELECT EXISTS(SELECT 1 FROM rolling_queue_batches \
     WHERE speculative_of_batch_id=?1 OR (speculative_of_batch_id IS NOT NULL AND state='forming'))";
const OPEN_SHADOWS_SQL: &str = "SELECT id FROM rolling_queue_batches \
     WHERE speculative_of_batch_id IS NOT NULL AND state='forming' ORDER BY rowid";
const ANY_OPEN_SHADOW_SQL: &str = "SELECT EXISTS(SELECT 1 FROM rolling_queue_batches \
     WHERE speculative_of_batch_id IS NOT NULL AND state='forming')";
const INSERT_SHADOW_SQL: &str = "INSERT INTO rolling_queue_batches(id, project_id, state, \
     member_ids_json, member_count, speculative_of_batch_id, created_at, row_version) \
     VALUES (?1,?2,'forming',?3,?4,?5,?6,1)";
const SETTLE_SHADOW_SQL: &str = "UPDATE rolling_queue_batches SET state='refused', settled_at=?2, \
     base_tip=COALESCE(?3, base_tip), candidate_oid=COALESCE(?4, candidate_oid), \
     gate_summary_json=?5, row_version=row_version+1 \
     WHERE id=?1 AND state='forming' AND speculative_of_batch_id IS NOT NULL";

const SHADOW_COVERAGE_SQL: &str = "SELECT json_extract(e.detail_json,'$.verdict'), \
     json_extract(e.detail_json,'$.skipped') \
     FROM rolling_queue_batches b CROSS JOIN rolling_queue_events e \
     WHERE b.project_id=?1 AND b.speculative_of_batch_id IS NOT NULL \
       AND e.batch_id=b.id AND e.kind='shadow_verdict' AND e.at>=?2";
const SHADOW_COVERAGE_WINDOW_DAYS: u32 = 7;

// Format: `disk_floor: <numbers>`, `<reason>; stop_unconfirmed` and `unreadable_run_record=<path>` all count under their first word.
fn skip_class(reason: &str) -> &str {
    reason
        .split([':', ';', '='])
        .next()
        .unwrap_or(reason)
        .trim()
}

fn sole_gating_parent(conn: &Connection) -> Result<Option<(Uuid, Vec<EntryRow>)>> {
    let mut gating = Vec::new();
    {
        let mut statement = conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS} FROM rolling_queue_entries \
             WHERE state='gating' ORDER BY sequence"
        ))?;
        for row in statement.query_map([], map_entry)? {
            gating.push(row?);
        }
    }
    let Some(batch) = gating.first().and_then(|row| row.batch_id) else {
        return Ok(None);
    };
    if gating.iter().any(|row| row.batch_id != Some(batch)) {
        return Ok(None);
    }
    let parent: Option<(String, Option<String>)> = conn
        .query_row(PARENT_STATE_SQL, [batch.to_string()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    if parent != Some(("gating".to_owned(), None)) {
        return Ok(None);
    }
    Ok(Some((batch, gating)))
}

fn shadowed(conn: &Connection, parent: Uuid) -> Result<bool> {
    Ok(conn.query_row(SHADOWED_SQL, [parent.to_string()], |row| row.get(0))?)
}

fn settle_shadow(
    tx: &Transaction<'_>,
    batch_id: Uuid,
    base: Option<&str>,
    candidate: Option<&str>,
    verdict: &serde_json::Value,
    now: DateTime<Utc>,
) -> Result<bool> {
    let settled = tx.execute(
        SETTLE_SHADOW_SQL,
        params![
            batch_id.to_string(),
            stamp(now),
            base,
            candidate,
            verdict.to_string()
        ],
    )?;
    if settled == 1 {
        record_event(
            tx,
            batch_id,
            SHADOW_VERDICT_EVENT,
            None,
            Some(verdict.clone()),
            now,
        )?;
    }
    Ok(settled == 1)
}

impl Store {
    pub fn rolling_queue_shadow_parent(&self) -> Result<Option<ShadowParent>> {
        Ok(sole_gating_parent(&self.conn)?.map(|(batch_id, rows)| {
            let (entries, repo_paths) = rows
                .into_iter()
                .map(|row| (row.entry, row.repo_path))
                .unzip();
            ShadowParent {
                batch_id,
                entries,
                repo_paths,
            }
        }))
    }

    // #8521: the one read of the batch history; the lane asks once per new parent and keeps the answer.
    pub fn rolling_queue_shadow_owned(&self, parent: Uuid) -> Result<bool> {
        shadowed(&self.conn, parent)
    }

    pub(super) fn rolling_queue_shadow_coverage(
        &self,
        project: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<RollingShadowCoverageV1>> {
        let since = now - chrono::Duration::days(i64::from(SHADOW_COVERAGE_WINDOW_DAYS));
        let mut coverage = RollingShadowCoverageV1 {
            window_days: SHADOW_COVERAGE_WINDOW_DAYS,
            ..RollingShadowCoverageV1::default()
        };
        let mut statement = self.conn.prepare(SHADOW_COVERAGE_SQL)?;
        let rows = statement.query_map(params![project.to_string(), stamp(since)], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })?;
        for row in rows {
            let (verdict, skipped) = row?;
            coverage.verdicts += 1;
            let judged = matches!(verdict.as_deref(), Some(VERDICT_GREEN | VERDICT_RED));
            match skipped.as_deref() {
                None if judged => coverage.compared += 1,
                reason => {
                    let class = reason.map_or("no_verdict", skip_class).to_owned();
                    *coverage.skipped.entry(class).or_default() += 1;
                }
            }
        }
        Ok((coverage.verdicts > 0).then_some(coverage))
    }

    pub fn rolling_queue_batch_state(&self, batch_id: Uuid) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(PARENT_STATE_SQL, [batch_id.to_string()], |row| row.get(0))
            .optional()?)
    }

    pub fn claim_rolling_queue_shadow_batch<'a>(
        &self,
        now: DateTime<Utc>,
        max: usize,
        parent: Uuid,
        repository_of: &dyn Fn(&str) -> String,
        publishes_apart: &dyn Fn(&str, &str) -> bool,
        held: &dyn Fn(&RollingQueueEntryV1) -> Option<QueuedProbeHold>,
        footprint_of: &dyn Fn(&str) -> Option<&'a LaneFootprint>,
    ) -> Result<Option<ShadowBatch>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some((batch, gating)) = sole_gating_parent(&tx)? else {
            return Ok(None);
        };
        let Some(parent_row) = gating.first().filter(|_| batch == parent && max > 0) else {
            return Ok(None);
        };
        let window = claim_window(&tx, false, held)?;
        let Some(head) = window.0.first() else {
            return Ok(None);
        };
        if head.project_id != parent_row.project_id
            || repository_of(&head.repo_path) != repository_of(&parent_row.repo_path)
        {
            return Ok(None);
        }
        let project = head.project_id.clone();
        let (entries, repo_paths, _) = fill_head_batch(
            window,
            max,
            repository_of,
            publishes_apart,
            held,
            footprint_of,
        );
        // #8521: the history is read last, only when a row is about to be written, so a claim with nothing ready reads none.
        if entries.is_empty() || shadowed(&tx, parent)? {
            return Ok(None);
        }
        let batch_id = Uuid::new_v4();
        let ids: Vec<Uuid> = entries.iter().map(|entry| entry.id).collect();
        let sources: Vec<&str> = entries
            .iter()
            .map(|entry| entry.source_commit.as_str())
            .collect();
        tx.execute(
            INSERT_SHADOW_SQL,
            params![
                batch_id.to_string(),
                project,
                serde_json::json!(ids).to_string(),
                ids.len() as i64,
                parent.to_string(),
                stamp(now),
            ],
        )?;
        record_event(
            &tx,
            batch_id,
            SHADOW_CLAIMED_EVENT,
            None,
            Some(serde_json::json!({ "parent": parent, "members": ids, "sources": sources })),
            now,
        )?;
        tx.commit()?;
        Ok(Some(ShadowBatch {
            batch_id,
            parent_batch_id: parent,
            entries,
            repo_paths,
        }))
    }

    pub fn settle_rolling_queue_shadow_batch(
        &self,
        batch_id: Uuid,
        base: Option<&str>,
        candidate: Option<&str>,
        verdict: &serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let settled = settle_shadow(&tx, batch_id, base, candidate, verdict, now)?;
        tx.commit()?;
        Ok(settled)
    }

    pub fn abandon_open_rolling_queue_shadow_batches(
        &self,
        verdict: &serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<Vec<Uuid>> {
        // #8521: the lane asks at start-up and after an uncertain claim or closure; a queue with no open shadow row takes no write lock.
        let any: bool = self
            .conn
            .query_row(ANY_OPEN_SHADOW_SQL, [], |row| row.get(0))?;
        if !any {
            return Ok(Vec::new());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let open: Vec<String> = {
            let mut statement = tx.prepare(OPEN_SHADOWS_SQL)?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut abandoned = Vec::new();
        for id in open {
            let id = parse_uuid(&id)?;
            if settle_shadow(&tx, id, None, None, verdict, now)? {
                abandoned.push(id);
            }
        }
        tx.commit()?;
        Ok(abandoned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::open_in_memory().unwrap()
    }

    fn entry(commit: char, session: Uuid) -> NewQueueEntry {
        NewQueueEntry {
            project_id: None,
            repo_path: "/repo".into(),
            source_commit: commit.to_string().repeat(40),
            source_session_id: session,
            owner_epic_id: None,
            binding: RollingQueueBinding::Unbound,
            work_key: None,
            migration_version: None,
            hot_files: Vec::new(),
            test_filters: vec!["rsid=one".into()],
            fixes_tests: Vec::new(),
            idempotency_key: format!("k-{commit}"),
        }
    }

    fn enqueue_by(store: &Store, commit: char, session: Uuid) -> Uuid {
        store
            .enqueue_rolling_queue_source(&entry(commit, session), Utc::now())
            .unwrap()
            .0
            .id
    }

    fn enqueue(store: &Store, commit: char) -> Uuid {
        enqueue_by(store, commit, Uuid::new_v4())
    }

    fn same(path: &str) -> String {
        path.to_owned()
    }

    fn claim_shadow(store: &Store, parent: Uuid) -> Option<ShadowBatch> {
        store
            .claim_rolling_queue_shadow_batch(
                Utc::now(),
                4,
                parent,
                &same,
                &|_, _| false,
                &|_| None,
                &|_| None,
            )
            .unwrap()
    }

    fn states(store: &Store) -> Vec<(String, String)> {
        let mut statement = store
            .conn
            .prepare("SELECT source_commit, state FROM rolling_queue_entries ORDER BY sequence")
            .unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?[..1].to_owned(), row.get(1)?))
            })
            .unwrap();
        rows.map(std::result::Result::unwrap).collect()
    }

    fn verdict(verdict: &str) -> serde_json::Value {
        serde_json::json!({ "verdict": verdict, "tree": "t", "base": "b" })
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_chain_claim_names_its_parent_and_leaves_every_entry_queued_8521() {
        let store = store();
        let (_a, b, c) = (
            enqueue(&store, 'a'),
            enqueue(&store, 'b'),
            enqueue(&store, 'c'),
        );
        let parent = store
            .claim_rolling_queue_batch(Utc::now(), 1)
            .unwrap()
            .unwrap();
        let shadow = claim_shadow(&store, parent.batch_id).expect("a shadow batch");
        assert_eq!(
            shadow
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [b, c],
            "the shadow takes what the next claim would take"
        );
        let (state, of): (String, String) = store
            .conn
            .query_row(
                "SELECT state, speculative_of_batch_id FROM rolling_queue_batches WHERE id=?1",
                [shadow.batch_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (state.as_str(), of),
            ("forming", parent.batch_id.to_string())
        );
        assert_eq!(
            states(&store),
            [("a", "gating"), ("b", "queued"), ("c", "queued")]
                .map(|(commit, state)| (commit.to_owned(), state.to_owned())),
            "no entry moved"
        );
        assert!(
            claim_shadow(&store, parent.batch_id).is_none(),
            "one shadow per parent"
        );
        assert!(store.rolling_queue_shadow_owned(parent.batch_id).unwrap());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_settled_shadow_changes_no_entry_and_the_next_claim_takes_the_same_members_8521() {
        let store = store();
        let (a, b, c) = (
            enqueue(&store, 'a'),
            enqueue(&store, 'b'),
            enqueue(&store, 'c'),
        );
        let parent = store
            .claim_rolling_queue_batch(Utc::now(), 1)
            .unwrap()
            .unwrap();
        let shadow = claim_shadow(&store, parent.batch_id).unwrap();
        for (settled, color) in [(true, "green"), (false, "red")] {
            assert_eq!(
                store
                    .settle_rolling_queue_shadow_batch(
                        shadow.batch_id,
                        Some(&"1".repeat(40)),
                        None,
                        &verdict(color),
                        Utc::now(),
                    )
                    .unwrap(),
                settled,
                "a shadow verdict is recorded once"
            );
        }
        let recorded: String = store
            .conn
            .query_row(
                "SELECT json_extract(detail_json,'$.verdict') FROM rolling_queue_events \
                 WHERE kind='shadow_verdict' AND batch_id=?1",
                [shadow.batch_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recorded, "green");
        assert_eq!(
            states(&store)[1..],
            [
                ("b".to_owned(), "queued".to_owned()),
                ("c".to_owned(), "queued".to_owned())
            ]
        );
        store
            .settle_rolling_queue_entry(
                a,
                RollingQueueEntryState::Refused,
                &RollingQueueOutcome {
                    refusal: Some("gate_failed".into()),
                    ..RollingQueueOutcome::default()
                },
                Utc::now(),
            )
            .unwrap();
        let next = store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        assert_eq!(
            next.entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [b, c],
            "the red parent's successors are claimed by the real gate, on the true tip"
        );
        assert!(!next.parallel_lane);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn nothing_is_shadow_claimed_behind_a_migration_a_bisect_or_a_second_lane_8521() {
        let store = store();
        let migration = store
            .enqueue_rolling_queue_source(
                &NewQueueEntry {
                    project_id: None,
                    repo_path: "/repo".into(),
                    source_commit: "d".repeat(40),
                    source_session_id: Uuid::new_v4(),
                    owner_epic_id: None,
                    binding: RollingQueueBinding::Unbound,
                    work_key: None,
                    migration_version: Some(900),
                    hot_files: Vec::new(),
                    test_filters: vec!["rsid=one".into()],
                    fixes_tests: Vec::new(),
                    idempotency_key: "k-d".into(),
                },
                Utc::now(),
            )
            .unwrap()
            .0
            .id;
        let b = enqueue(&store, 'b');
        let parent = store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        assert_eq!(parent.entries[0].id, migration);
        let seen = store
            .rolling_queue_shadow_parent()
            .unwrap()
            .expect("the gating parent");
        assert_eq!(
            seen.entries[0].migration_version,
            Some(900),
            "the caller sees the migration"
        );
        store
            .begin_rolling_queue_bisect(parent.batch_id, "red", Utc::now())
            .unwrap();
        assert!(
            store.rolling_queue_shadow_parent().unwrap().is_none(),
            "not behind a bisect"
        );
        assert!(claim_shadow(&store, parent.batch_id).is_none());
        assert_eq!(states(&store)[1], ("b".to_owned(), "queued".to_owned()));
        let _ = b;
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_open_shadow_is_abandoned_once_and_strands_nothing_8521() {
        let store = store();
        let (_a, b) = (enqueue(&store, 'a'), enqueue(&store, 'b'));
        let parent = store
            .claim_rolling_queue_batch(Utc::now(), 1)
            .unwrap()
            .unwrap();
        let shadow = claim_shadow(&store, parent.batch_id).unwrap();
        let abandoned = store
            .abandon_open_rolling_queue_shadow_batches(&verdict("none"), Utc::now())
            .unwrap();
        assert_eq!(abandoned, [shadow.batch_id]);
        assert!(
            store
                .abandon_open_rolling_queue_shadow_batches(&verdict("none"), Utc::now())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .rolling_queue_batch_state(shadow.batch_id)
                .unwrap()
                .as_deref(),
            Some("refused")
        );
        assert!(
            store
                .requeue_gating_rolling_queue_entry(parent.entries[0].id, Utc::now())
                .unwrap()
        );
        let again = store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        assert_eq!(
            again
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [parent.entries[0].id, b],
            "after a restart the real gate claims the parent and its successor together"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_expedited_arrival_is_not_in_the_shadow_and_heads_the_next_real_claim_8521() {
        let store = store();
        let (_a, b) = (enqueue(&store, 'a'), enqueue(&store, 'b'));
        let parent = store
            .claim_rolling_queue_batch(Utc::now(), 1)
            .unwrap()
            .unwrap();
        let shadow = claim_shadow(&store, parent.batch_id).unwrap();
        assert_eq!(
            shadow
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [b]
        );
        let urgent = enqueue(&store, 'e');
        store
            .conn
            .execute(
                "UPDATE rolling_queue_entries SET test_filters_json=json_insert(test_filters_json,'$[#]','expedited=fix') WHERE id=?1",
                [urgent.to_string()],
            )
            .unwrap();
        store
            .settle_rolling_queue_entry(
                parent.entries[0].id,
                RollingQueueEntryState::Published,
                &RollingQueueOutcome::default(),
                Utc::now(),
            )
            .unwrap();
        let next = store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        assert_eq!(
            next.entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [urgent, b],
            "the expedited entry gates first; the shadow's tree is not the one gated"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_shadow_member_that_is_superseded_or_refused_strands_nothing_8521() {
        let store = store();
        let session = Uuid::new_v4();
        let a = enqueue(&store, 'a');
        let b = enqueue_by(&store, 'b', session);
        let c = enqueue(&store, 'c');
        let parent = store
            .claim_rolling_queue_batch(Utc::now(), 1)
            .unwrap()
            .unwrap();
        let shadow = claim_shadow(&store, parent.batch_id).unwrap();
        assert_eq!(shadow.entries.len(), 2);
        let replacement = store
            .enqueue_rolling_queue_source_superseding(
                &entry('f', session),
                None,
                Some((b, &"b".repeat(40))),
                Utc::now(),
            )
            .unwrap()
            .0;
        store
            .refuse_queued_rolling_queue_entry_conflicting_with_rolling(
                c,
                &"c".repeat(40),
                "conflicts with the tip",
                Utc::now(),
            )
            .unwrap();
        assert!(
            store
                .settle_rolling_queue_shadow_batch(
                    shadow.batch_id,
                    None,
                    None,
                    &verdict("green"),
                    Utc::now()
                )
                .unwrap(),
            "the shadow verdict is recorded for a tree no gate will test"
        );
        store
            .settle_rolling_queue_entry(
                a,
                RollingQueueEntryState::Published,
                &RollingQueueOutcome::default(),
                Utc::now(),
            )
            .unwrap();
        let next = store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        assert_eq!(
            next.entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [replacement.id],
            "the real gate tests the replacement, on the true tip"
        );
        let settled = |id: Uuid| store.get_rolling_queue_entry(id).unwrap().unwrap().state;
        assert_eq!(settled(b), RollingQueueEntryState::Superseded);
        assert_eq!(settled(c), RollingQueueEntryState::Refused);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_shadow_batch_does_not_hide_the_last_docs_turn_8521() {
        let store = store();
        let (_a, _b) = (enqueue(&store, 'a'), enqueue(&store, 'b'));
        let parent = store
            .claim_rolling_queue_batch(Utc::now(), 1)
            .unwrap()
            .unwrap();
        store
            .record_rolling_queue_batch_event(
                parent.batch_id,
                docs_turn::DOCS_TURN_CLAIMED,
                None,
                None,
                Utc::now(),
            )
            .unwrap();
        assert!(store.rolling_queue_last_batch_was_docs_turn().unwrap());
        claim_shadow(&store, parent.batch_id).expect("a shadow batch row after the docs turn");
        assert!(
            store.rolling_queue_last_batch_was_docs_turn().unwrap(),
            "the last real batch is still the docs turn"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn project(store: &Store) -> Uuid {
        let (id, now) = (Uuid::new_v4(), Utc::now());
        store
            .insert_project(&rsi_common::types::Project {
                id,
                name: format!("shadow-fixture-{id}"),
                path: None,
                description: None,
                color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn enqueue_in(store: &Store, commit: char, project: Uuid) -> Uuid {
        let mut new = entry(commit, Uuid::new_v4());
        new.project_id = Some(project);
        store
            .enqueue_rolling_queue_source(&new, Utc::now())
            .unwrap()
            .0
            .id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_shadow_never_pairs_batches_of_two_projects_8657() {
        let store = store();
        let (one, two) = (project(&store), project(&store));
        enqueue_in(&store, 'a', one);
        enqueue_in(&store, 'b', two);
        let parent = store
            .claim_rolling_queue_batch(Utc::now(), 1)
            .unwrap()
            .unwrap();
        assert!(claim_shadow(&store, parent.batch_id).is_none());
        assert!(!store.rolling_queue_shadow_owned(parent.batch_id).unwrap());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_rolling_health_counts_a_weeks_shadow_verdicts_by_skip_reason_8657() {
        let store = store();
        let settled_at = DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let (one, two) = (project(&store), project(&store));
        for commit in ['a', 'b', 'c', 'd', 'e', 'f'] {
            enqueue_in(&store, commit, one);
        }
        for detail in [
            serde_json::json!({ "verdict": "green", "skipped": null }),
            serde_json::json!({ "verdict": "none", "skipped": "other_gate" }),
            serde_json::json!({ "verdict": "none", "skipped": "disk_floor: 1.0 GiB free" }),
            serde_json::json!({ "verdict": "none", "skipped": "disk_floor: 2.0 GiB free" }),
            serde_json::json!({ "verdict": "none", "skipped": null }),
        ] {
            let parent = store
                .claim_rolling_queue_batch(Utc::now(), 1)
                .unwrap()
                .unwrap();
            let shadow = claim_shadow(&store, parent.batch_id).unwrap();
            store
                .settle_rolling_queue_shadow_batch(shadow.batch_id, None, None, &detail, settled_at)
                .unwrap();
            store
                .settle_rolling_queue_entry(
                    parent.entries[0].id,
                    RollingQueueEntryState::Published,
                    &RollingQueueOutcome::default(),
                    Utc::now(),
                )
                .unwrap();
        }
        let health = store.rolling_health_for_project(one, settled_at).unwrap();
        let coverage = health.shadow_lane.clone().expect("verdicts this week");
        assert_eq!(
            (coverage.window_days, coverage.verdicts, coverage.compared),
            (7, 5, 1)
        );
        assert_eq!(
            coverage.skipped,
            [("disk_floor", 2), ("no_verdict", 1), ("other_gate", 1)]
                .map(|(reason, count)| (reason.to_owned(), count))
                .into()
        );
        assert!(
            health.render_block().contains(
                "shadow lane (7d): compared 1 of 4 RSI verdicts; skipped: disk_floor=2, no_verdict=1, other_gate=1"
            ),
            "{}",
            health.render_block()
        );
        let later = settled_at + chrono::Duration::days(8);
        for (project, at) in [(one, later), (two, settled_at)] {
            let health = store.rolling_health_for_project(project, at).unwrap();
            assert_eq!(health.shadow_lane, None);
        }
    }
}
