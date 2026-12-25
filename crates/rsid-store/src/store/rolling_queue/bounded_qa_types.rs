//! Durable full-library QA obligations for bounded gates (#2092): bounded
//! library tests or bounded bin/integration targets (#2094), and every publish
//! gated on filters the queue derived (#2112, a `bounded_qa_obliged` event).
//! Reuse queue audit events and agent jobs; terminal queue rows stay immutable.

use super::*;
use rsi_common::failure_signature::Matcher;

/// A project's published entries, newest first: `?2` limit, `?3` include
/// unbatched (legacy) entries, `?4` an optional `finished_at` floor. The column
/// list is [`ENTRY_COLUMNS`] (a test compares the copies). #6522: the
/// per-minute `health_anomaly` QA-lag read runs it under the Store lock, so it
/// seeks the #6522 partial index `rolling_queue_published_project_sequence`,
/// which also holds `finished_at`: the floor is judged in the index instead of
/// behind each row's `test_filters_json` overflow pages.
#[cfg(any(test, feature = "test-seam"))]
pub const PUBLISHED_ENTRIES_SQL: &str = "SELECT sequence, id, project_id, repo_path, source_commit, source_session_id, owner_epic_id, binding, work_key, migration_version, hot_files_json, test_filters_json, state, outcome_json, enqueued_at, finished_at, wake_session_id, batch_id, issue, json_quote(gate), coalesce(cargo_selection_json, 'null'), CASE WHEN json_valid(provenance_json) THEN CASE json_type(provenance_json, '$.claim') WHEN 'object' THEN json_extract(provenance_json, '$.claim') END END FROM rolling_queue_entries \
     WHERE project_id=?1 AND state='published' AND (?3 OR batch_id IS NOT NULL) \
       AND (?4 IS NULL OR finished_at IS NULL OR finished_at >= ?4) \
     ORDER BY sequence DESC LIMIT ?2";

/// The newest full-library QA receipt among `?1` projects (JSON array; NULL =
/// every project). #6522: the per-minute `health_anomaly` red-QA read runs it
/// under the Store lock; a project with no receipt walked every queue event,
/// so it walks the migration's `rolling_queue_events_qa_finished` partial
/// index, seeking each entry by id (`health_pass_plan_tests`).
#[cfg(any(test, feature = "test-seam"))]
pub const NEWEST_QA_RECEIPT_IN_SQL: &str =
    "SELECT e.at, COALESCE(json_extract(e.detail_json,'$.passed'),0),
                        json_extract(e.detail_json,'$.sha'), json_extract(e.detail_json,'$.issue'),
                        q.project_id, json_extract(e.detail_json,'$.failing_tests'),
                        json_extract(e.detail_json,'$.failing_tests_total'),
                        json_extract(e.detail_json,'$.job_id'),
                        COALESCE(json_extract(e.detail_json,'$.published_through'), q.finished_at)
                 FROM rolling_queue_events e JOIN rolling_queue_entries q ON q.id=e.entry_id
                 WHERE e.kind='bounded_qa_finished'
                   AND (?1 IS NULL OR q.project_id IN (SELECT value FROM json_each(?1)))
                 ORDER BY e.id DESC LIMIT 1";

#[derive(Clone, Debug)]
pub struct BoundedQaLanding {
    pub entry: RollingQueueEntryV1,
    pub batch_id: Uuid,
    pub project_id: Option<Uuid>,
    pub repo_path: String,
    pub job_id: Option<Uuid>,
    pub qa_sha: Option<String>,
    /// Where the bound run executes (#2120); `None` before dispatch and for
    /// receipts written before #2120 (those are hub jobs).
    pub placement: Option<BoundedQaPlacement>,
    /// When the bound run was dispatched (#2120 receipts only).
    pub requested_at: Option<DateTime<Utc>>,
    /// #2155: a start recorded before it was sent whose binding never
    /// followed (the hub stopped, or the binding write failed, in between).
    /// Always `None` once `job_id` is set.
    pub intent: Option<BoundedQaIntent>,
}

/// The satellite start the hub recorded before sending it (#2155): the exact
/// peer, run id and commit. The satellite may have accepted the start, so an
/// unresolved intent is reconciled with that peer under that run id and is
/// never placed elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedQaIntent {
    pub run_id: Uuid,
    pub sha: String,
    pub peer_id: Uuid,
    pub peer_label: String,
}

/// Where one full-library QA attempt runs (#2120). Serialized into the
/// `bounded_qa_requested` and `bounded_qa_finished` receipts as `ran_on` plus
/// its fields.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "ran_on", rename_all = "snake_case")]
pub enum BoundedQaPlacement {
    /// This daemon's own recipe job; `reason` says why no satellite took it.
    Hub { reason: String },
    /// A paired project satellite's recipe job, polled over its link.
    /// `job_id` in the receipt is the hub's run id; `remote_job_id` is the
    /// satellite's own job, `None` while an uncertain dispatch (a lost reply,
    /// #180) is unconfirmed: the run stays bound to this peer and run id.
    Satellite {
        peer_id: Uuid,
        peer_label: String,
        remote_job_id: Option<Uuid>,
    },
    /// #4231: a `cloud_sweep` QA lane on an AWS spot host, under the
    /// operator's spend caps. `reason` says why it ran there (the route after
    /// every satellite declined, or a sweep submitted outside the route).
    Cloud {
        #[serde(default)]
        reason: String,
    },
}

/// #4231: the `ran_on: cloud` reason of a GREEN `cloud_sweep` submitted
/// outside the automatic route, recorded as the project's QA pass.
pub const CLOUD_SWEEP_SUBMITTED: &str = "cloud_sweep job submitted outside the QA route";

/// #6935: the typed reason of a `bounded_qa_retired` receipt for a landing no
/// full-library run can ever cover: its source commit is in neither its
/// landed SHA nor published rolling, while the landed SHA is on rolling (an
/// entry published as already on rolling). Retiring it passes nothing.
pub const BOUNDED_QA_NEVER_COVERABLE: &str = "never_coverable";

/// The settled attempt's evidence beside `passed` (#2120): where it ran, the
/// exit code, the failing tests and the job log, recorded on every covered
/// landing's `bounded_qa_finished` receipt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundedQaRun {
    pub placement: Option<BoundedQaPlacement>,
    pub exit_code: Option<i32>,
    pub failing_tests: Vec<String>,
    pub log_path: Option<String>,
    /// Panic evidence from the executing host, when available. Internal only;
    /// satellite receipts currently carry outcomes without panic payloads.
    pub failure_matchers: std::collections::BTreeMap<String, Matcher>,
    /// #6739: failures the job result did not name (it cut its list); the
    /// receipt counts them in `failing_tests_total`.
    pub failing_tests_omitted: u32,
    /// #6739: how the run ended; `None` when nothing ran (a gap or a stale
    /// replay). Only a finished run can prove a QA escape-set member green.
    pub terminal: Option<BoundedQaTerminal>,
    pub load_suspected: std::collections::BTreeSet<String>,
    // #9425: each failing test the recipe re-ran alone (both outcomes); one that passed alone is a flake.
    pub isolated_retries: Vec<rsi_common::qa_isolated_retry::IsolatedRetry>,
}

/// #6739: how a full-library QA run ended, recorded as `terminal` on its
/// `bounded_qa_finished` receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundedQaTerminal {
    /// The tests ran to the end (green, or red with every failure reported).
    Finished,
    /// The job timeout stopped it.
    TimedOut,
    /// Somebody cancelled it.
    Cancelled,
    /// Anything else stopped it before its tests finished (a lost job, a
    /// typed infrastructure refusal).
    Interrupted,
}

impl BoundedQaTerminal {
    /// The receipt's `terminal` value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[path = "health_pass_plan_tests.rs"]
mod health_pass_plan_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::Project;

    fn fixture() -> (Store, String) {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: "bounded-qa-fixture".into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let details = [
            "gate_timing=selection=bounded selected=400 reached=7613",
            "gate_timing=selection=bounded selected=400 reached=7613",
            "gate_timing=selection=closure selected=1 reached=1",
        ];
        for (index, source) in ['a', 'b', 'c'].into_iter().enumerate() {
            store
                .enqueue_rolling_queue_source(
                    &NewQueueEntry {
                        project_id: Some(project),
                        repo_path: "/tmp/qa-repo".into(),
                        source_commit: source.to_string().repeat(40),
                        source_session_id: Uuid::new_v4(),
                        owner_epic_id: None,
                        binding: rsi_common::rolling_queue::RollingQueueBinding::Unbound,
                        work_key: None,
                        migration_version: None,
                        hot_files: vec![],
                        test_filters: vec![],
                        fixes_tests: Vec::new(),
                        idempotency_key: format!("source-{index}"),
                    },
                    now,
                )
                .unwrap();
        }
        let batch = store
            .claim_rolling_queue_batch(now, details.len())
            .unwrap()
            .unwrap();
        let outcomes: Vec<_> = batch
            .entries
            .iter()
            .zip(details)
            .map(|(entry, detail)| {
                (
                    entry.id,
                    RollingQueueEntryState::Published,
                    RollingQueueOutcome {
                        landed_sha: Some("d".repeat(40)),
                        detail: Some(detail.into()),
                        ..Default::default()
                    },
                )
            })
            .collect();
        store.settle_rolling_queue_entries(&outcomes, now).unwrap();
        (store, batch.entries[0].id.to_string())
    }

    /// #4056: the per-entry reads of `rolling_queue_events` that remain after
    /// #4053 (restart requeue count, the dispatch/bind guards with the
    /// capacity-deferred cut, the finished guard, the hold-reason read, the
    /// #6611 hold-since read). Each
    /// is copied from the production statement of the same name; the
    /// `bounded_qa_landings` read is covered by its own plan test above.
    const ENTRY_EVENT_READS: [&str; 6] = [
        "SELECT COUNT(*) FROM rolling_queue_events
         WHERE kind='requeued_after_restart' AND entry_id=?1",
        "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
         WHERE entry_id=?1 AND (kind='bounded_qa_finished'
           OR (kind='bounded_qa_requested'
               AND id > COALESCE((SELECT MAX(id) FROM rolling_queue_events
                   WHERE entry_id=?1 AND kind='bounded_qa_capacity_deferred'), 0))))",
        "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
         WHERE entry_id=?1 AND kind='bounded_qa_requested'
           AND id > COALESCE((SELECT MAX(id) FROM rolling_queue_events
               WHERE entry_id=?1 AND kind='bounded_qa_capacity_deferred'), 0))",
        "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
         WHERE entry_id=?1 AND kind='bounded_qa_finished')",
        "SELECT kind, json_extract(detail_json,'$.reason') FROM rolling_queue_events
         WHERE entry_id=?1 AND kind IN
           ('bounded_qa_held','bounded_qa_requested','bounded_qa_capacity_deferred')
         ORDER BY id DESC LIMIT 1",
        "SELECT kind, json_extract(detail_json,'$.reason'), at FROM rolling_queue_events
         WHERE entry_id=?1 AND kind IN
           ('bounded_qa_held','bounded_qa_requested','bounded_qa_capacity_deferred')
         ORDER BY id DESC LIMIT 1",
    ];

    /// The plan lines of `sql` that touch `rolling_queue_events`.
    fn events_plan(store: &Store, sql: &str, entry: &str) -> Vec<String> {
        let mut statement = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}")) // sql-dynamic-ok: test-only const text
            .unwrap();
        let details: Vec<String> = statement
            .query_map([entry], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        details
            .into_iter()
            .filter(|line| line.contains("rolling_queue_events"))
            .collect()
    }

    fn assert_entry_reads_use_index(store: &Store, entry: &str, indexed: bool) {
        for sql in ENTRY_EVENT_READS {
            let plan = events_plan(store, sql, entry);
            assert!(!plan.is_empty(), "no events access in the plan of {sql}");
            for line in &plan {
                assert_eq!(
                    line.contains("rolling_queue_events_by_entry"),
                    indexed,
                    "indexed={indexed} expected for `{line}` in {sql}"
                );
                if indexed {
                    assert!(
                        line.starts_with("SEARCH rolling_queue_events USING"),
                        "per-entry read must SEARCH by the index, got `{line}`"
                    );
                }
            }
        }
    }

    /// #4056: a fresh store has the `(entry_id, kind, id)` index and every
    /// per-entry events read uses it.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn entry_event_reads_search_the_entry_index_4056() {
        let (store, entry) = fixture();
        assert_entry_reads_use_index(&store, &entry, true);
    }

    /// #4056: a V190 store with queue history upgrades through V191 in place:
    /// the migration adds the index without touching a row, and the same reads
    /// change from no index to the index.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn migration_adds_the_entry_event_index_to_a_previous_head_store_4056() {
        // V191 introduced the index. Keep its historical predecessor fixed as
        // later migrations advance the current schema head (#4305).
        const PRE_INDEX_VERSION: i32 = 190;
        let (store, entry) = fixture();
        let events = |store: &Store| -> Vec<(i64, String, Option<String>, Option<String>)> {
            store
                .conn
                .prepare(
                    "SELECT id, kind, entry_id, detail_json FROM rolling_queue_events ORDER BY id",
                )
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let before_rows = events(&store);
        assert!(!before_rows.is_empty(), "the fixture records queue events");
        crate::store::tests::rewind_store_to_schema_version(&store.conn, PRE_INDEX_VERSION);
        let rewound_catalog = crate::store::catalog_sql_by_name(&store.conn);
        assert!(
            !rewound_catalog
                .iter()
                .any(|(name, _)| name == "rolling_queue_events_by_entry"),
            "the V190 catalog has no entry index"
        );
        assert_entry_reads_use_index(&store, &entry, false);
        store.init_schema().unwrap();
        // A second pass over the upgraded store is a no-op: the `user_version`
        // gate skips the migration, so its statement is not even run again.
        store.init_schema().unwrap();
        crate::store::assert_catalog_preserved_across_replay(
            &rewound_catalog,
            &store.conn,
            PRE_INDEX_VERSION,
        );
        assert_eq!(
            events(&store),
            before_rows,
            "the migration rewrites no event"
        );
        assert_entry_reads_use_index(&store, &entry, true);
    }
}
