// #9145: periodic loops (auto_dispatch, health_anomaly, manager_v2_reconcile_notices) scanned whole tables under the Store lock; additive partial indexes bound each read.
impl Store {
    fn migrate_v232(&self, version: i32) -> Result<()> {
        if version < 232 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS topology_executions_issue
                   ON topology_executions(
                     json_extract(input_json,'$.issue.project_id'),
                     json_extract(input_json,'$.issue.display_number')
                   )
                   WHERE json_extract(input_json,'$.issue.project_id') IS NOT NULL
                     AND json_extract(input_json,'$.issue.display_number') IS NOT NULL;
                 CREATE INDEX IF NOT EXISTS topology_executions_schedule_vendor
                   ON topology_executions(requested_by_kind)
                   WHERE requested_by_kind='schedule'
                     AND json_type(input_json,'$.vendor')='text';
                 CREATE INDEX IF NOT EXISTS topology_node_attempts_live_session
                   ON topology_node_attempts(node_kind,status,execution_id)
                   WHERE node_kind='session' AND status IN ('launching','running');
                 CREATE INDEX IF NOT EXISTS issue_handoffs_auto_dispatch_retry
                   ON issue_handoffs(issue_id,idempotency_key)
                   WHERE idempotency_key GLOB 'kaizen-intake:v1:auto-dispatch-retry:*';
                 CREATE INDEX IF NOT EXISTS issues_open_unarchived_project
                   ON issues(project_id)
                   WHERE status='Open' AND archived_at IS NULL;
                 CREATE INDEX IF NOT EXISTS issues_open_auto_dispatch_label
                   ON issues(project_id,status,updated_at,id)
                   WHERE status IN ('Open','InProgress')
                     AND archived_at IS NULL
                     AND instr(lower(labels),'dispatch:auto')>0;
                 CREATE INDEX IF NOT EXISTS agent_jobs_settled_cloud_qa
                   ON agent_jobs(kind,sequence)
                   WHERE kind='cloud_sweep' AND state IN ('succeeded','failed','lost')
                     AND COALESCE(json_extract(params_json,'$.lane'),'qa')='qa';
                 CREATE INDEX IF NOT EXISTS sessions_usage_limit_stop_reason
                   ON sessions(stop_reason,updated_at)
                   WHERE stop_reason IN ('provider_usage_limit','provider_error:codex_usage_limit');
                 CREATE INDEX IF NOT EXISTS scheduled_jobs_provider_window_warnings
                   ON scheduled_jobs(wake_session_id,updated_at)
                   WHERE json_valid(schedule_json)
                     AND json_type(schedule_json,'$.provider_window_warnings')='array';
                 CREATE INDEX IF NOT EXISTS harness_manager_v2_events_record_version
                   ON harness_manager_v2_events(
                     project_id,manager_session_id,scope_version,kind,record_key,row_version,sequence
                   )
                   WHERE kind IN ('intent','work','request','coordinator_error');
                 CREATE INDEX IF NOT EXISTS harness_manager_v2_pending_decisions
                   ON harness_manager_v2_records(
                     project_id,manager_session_id,scope_version,created_at,record_key
                   )
                   WHERE kind='decision' AND archived=0
                     AND json_extract(payload_json,'$.status')='pending';
                 CREATE INDEX IF NOT EXISTS harness_manager_v2_work_facts_notice_page
                   ON harness_manager_v2_work_facts(project_id,epic_id,record_key)
                   WHERE kind='work' AND archived=0;
                 CREATE INDEX IF NOT EXISTS harness_manager_v2_operation_issue_workers
                   ON harness_manager_v2_operations(project_id,state)
                   WHERE kind='lifecycle_action'
                     AND json_extract(payload_json,'$.issue_binding.issue_id') IS NOT NULL
                     AND json_extract(payload_json,'$.issue_binding.review_of') IS NULL
                     AND coalesce(json_extract(payload_json,'$.request.operation.build_free'),0)=0;",
            )?;
            tx.pragma_update(None, "user_version", 232)?;
            tx.commit()?;
        }
        Ok(())
    }
}
