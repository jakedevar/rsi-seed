const RETIRED_SYSTEM_TABLES: &[&str] = &[
    "background_queue",
    "chain_iterations",
    "closure_cleanup_actions",
    "closure_cleanup_proofs",
    "closure_events",
    "closure_evidence",
    "closure_final_gate_attempt_receipts",
    "closure_gate_failure_settlements",
    "closure_integration_attempts",
    "closure_integration_queue",
    "closure_operator_requests",
    "closure_output_validations",
    "closure_programs",
    "closure_receipt_consumptions",
    "closure_source_launch_reservations",
    "closure_source_sessions",
    "closure_sources",
    "closure_target_leases",
    "entity_cards",
    "idea_collection_memberships",
    "idea_collections",
    "idea_compatibility_mappings",
    "idea_program_run_actions",
    "idea_program_run_attempt_refs",
    "idea_program_run_budgets",
    "idea_program_run_gates",
    "idea_program_run_locks",
    "idea_program_run_transitions",
    "idea_program_runs",
    "idea_relationships",
    "integration_receipts",
    "issue_tracker_dispatches",
    "recursive_cancellation_requests",
    "recursive_diff_files",
    "recursive_diff_summaries",
    "recursive_execution_artifacts",
    "recursive_injection_batches",
    "recursive_lifecycle_events",
    "recursive_live_attempts",
    "recursive_live_interrupts",
    "recursive_live_output_validations",
    "recursive_recovery_deferred_graphs",
    "recursive_recovery_graph_states",
    "recursive_recovery_passes",
    "recursive_scheduler_report_steps",
    "recursive_scheduler_reports",
    "recursive_scheduler_run_events",
    "recursive_scheduler_runs",
    "recursive_task_attempts",
    "recursive_task_edges",
    "recursive_task_graphs",
    "recursive_task_nodes",
    "recursive_test_results",
    "recursive_topology_graph_links",
    "recursive_topology_task_links",
    "recursive_typed_artifact_roles",
];

impl Store {
    fn migrate_v225(&self, version: i32) -> Result<()> {
        if version < 225 {
            let foreign_keys: bool = self
                .conn
                .pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
            self.conn.pragma_update(None, "foreign_keys", false)?;
            let outcome = (|| -> Result<()> {
                let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
                for table in RETIRED_SYSTEM_TABLES {
                    let exists = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
                        [table],
                        |row| row.get::<_, bool>(0),
                    )?;
                    if !exists {
                        continue;
                    }
                    let unexpected_rows = if *table == "recursive_recovery_passes" {
                        tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM recursive_recovery_passes
                                WHERE source <> 'startup' OR status <> 'completed'
                                   OR stop_reason IS NOT 'completed'
                                   OR checked <> 0 OR recovered <> 0 OR quarantined <> 0
                                   OR deferred <> 0 OR skipped <> 0 OR errors <> 0
                                   OR last_graph_id IS NOT NULL OR error IS NOT NULL)",
                            [],
                            |row| row.get::<_, bool>(0),
                        )?
                    } else {
                        tx.query_row(
                            &format!("SELECT EXISTS(SELECT 1 FROM {table})"),
                            [],
                            |row| row.get::<_, bool>(0),
                        )?
                    };
                    if unexpected_rows {
                        return Err(DaemonError::Store(format!(
                            "retired system table {table} contains rows outside the approved drop"
                        )));
                    }
                    tx.execute(&format!("DROP TABLE {table}"), [])?;
                }
                tx.pragma_update(None, "user_version", 225)?;
                tx.commit()?;
                Ok(())
            })();
            self.conn
                .pragma_update(None, "foreign_keys", foreign_keys)?;
            outcome?;
        }
        Ok(())
    }
}
