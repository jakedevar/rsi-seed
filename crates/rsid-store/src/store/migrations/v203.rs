// rsi-migration: additive
// #6522: the per-minute `health_anomaly` wake pass held the Store lock for
// seconds on the live hub (2.9 s, wake_when.rs), once per manager seat. Its
// reads had no usable index; measured on a copy of the live store (pages a
// fresh connection reads, i.e. the cold-cache cost):
// * the creation-cap raise path asks whether a hub pushed the project policy
//   (`project_policy_pushed_by_hub`): an EXISTS no row satisfies, so it read
//   every `harness_manager_v2_events` row of the project (~96k pages, 3.4 s
//   cold, for the hub project; the dominant hold);
// * the hub provider-fault reads (`provider_launch_stats`,
//   `models_unavailable`) scanned `sessions` for a day or week of rows (~20k);
// * the creation-cap topology charge (`topology_created_times`) scanned every
//   `topology_node_attempts` row, even for a project with no executions (~10k);
// * the QA receipt reads (`untracked_red_bounded_qa_in`,
//   `rolling_qa_green_for_project`) scanned `rolling_queue_events` newest
//   first for a project with no receipt (~7k), and the QA-lag published-entry
//   read judged `finished_at` behind each row's `test_filters_json` overflow
//   chain (~12k);
// * the blocked-execution read scanned `topology_executions` (~4k).
// Partial indexes keep unrelated writes free; the plain one (sessions) is small.
// No row changes. Replay-safe over a rewound user_version: IF NOT EXISTS.
impl Store {
    fn migrate_v203(&self, version: i32) -> Result<()> {
        if version < 203 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS harness_manager_v2_events_satellite_policy
                   ON harness_manager_v2_events(project_id)
                   WHERE kind='satellite_policy';
                 CREATE INDEX IF NOT EXISTS sessions_created_at
                   ON sessions(created_at);
                 CREATE INDEX IF NOT EXISTS topology_executions_manager_scope
                   ON topology_executions(project_id,scope_version)
                   WHERE requested_by_kind='manager';
                 CREATE INDEX IF NOT EXISTS topology_executions_blocked
                   ON topology_executions(updated_at)
                   WHERE status='blocked';
                 CREATE INDEX IF NOT EXISTS rolling_queue_events_qa_finished
                   ON rolling_queue_events(id,entry_id)
                   WHERE kind='bounded_qa_finished';
                 CREATE INDEX IF NOT EXISTS rolling_queue_events_qa_passed
                   ON rolling_queue_events(id,entry_id)
                   WHERE kind='bounded_qa_finished'
                     AND json_extract(detail_json,'$.passed')=1;
                 CREATE INDEX IF NOT EXISTS rolling_queue_published_project_sequence
                   ON rolling_queue_entries(project_id,state,sequence,finished_at)
                   WHERE state='published';",
            )?;
            tx.pragma_update(None, "user_version", 203)?;
            tx.commit()?;
        }
        Ok(())
    }
}
