// The one place that says which pre-existing catalog objects a migration alters.
//
// A migration that `ALTER`s, drops or rebuilds an object an older migration
// created changes that object's `sqlite_master` SQL, so a test that pins the
// pre-existing catalog across a rewind-and-replay must not demand the old text
// for it. Tests call `assert_catalog_preserved_across_replay` (below), which
// reads this table: an object listed for a version above the rewind point must
// end the replay either unchanged or byte-equal to the head catalog; every other
// pre-existing object must be unchanged exactly. No test keeps its own list.
//
// `tools/check-released-migrations.py` refuses a NEW migration file whose SQL
// `ALTER`s, drops or renames an existing object, or calls a `rebuild_*` helper,
// without an entry here, and names the entry to add. It is deliberately
// conservative: a false refusal costs one line here, a missed entry costs a
// merge-queue gate round. It reads only the migration file, so a rebuild hidden
// behind a helper not named `rebuild_*` is not seen: list it yourself.
//
// Entry format (the guard parses it): `(version, &["object", ...]),`.

/// The table is complete for every version ABOVE this one. A test that rewinds
/// below it panics until the missing versions are backfilled (read each
/// `migrations/vNNN.rs` for `ALTER`, `DROP`, rename or rebuild of older objects).
#[cfg(test)]
pub(crate) const MIGRATION_ALTERED_OBJECTS_COMPLETE_ABOVE: i32 = 160;

/// Pre-existing objects each migration alters, by migration version.
#[cfg(test)]
#[rustfmt::skip]
pub(crate) const MIGRATION_ALTERED_OBJECTS: &[(i32, &[&str])] = &[
    // #9439: the operator message row gains its original target and typed hold reason.
    (238, &["operator_messages"]),
    // #9428: `sessions.provider_model_mismatch_json` records the typed init mismatch on the session row.
    (236, &["sessions"]),
    // #9289: the review forward trigger admits a Local in-turn child.
    (234, &["manager_review_assignments_v121_forward"]),
    // #8630: the variant registry records the deciding manager session.
    (227, &["topology_variants"]),
    (225, &[
        "background_queue", "chain_iterations", "closure_cleanup_actions", "closure_cleanup_proofs",
        "closure_cleanup_proofs_no_delete", "closure_cleanup_proofs_no_update",
        "closure_destination_claim_no_reacquire", "closure_destination_release_guard", "closure_events",
        "closure_events_no_delete", "closure_events_no_update", "closure_evidence", "closure_evidence_no_delete",
        "closure_evidence_no_update", "closure_final_gate_attempt_receipts",
        "closure_final_gate_attempt_receipts_no_delete", "closure_final_gate_attempt_receipts_no_update",
        "closure_gate_failure_settlements", "closure_integration_attempts", "closure_integration_queue",
        "closure_operator_requests", "closure_operator_requests_no_delete", "closure_operator_requests_no_update",
        "closure_output_validations", "closure_output_validations_no_delete",
        "closure_output_validations_no_update", "closure_programs", "closure_programs_identity_immutable",
        "closure_receipt_consumptions", "closure_receipt_consumptions_no_delete",
        "closure_receipt_consumptions_no_update", "closure_source_launch_reservations",
        "closure_source_launch_reservations_identity_immutable", "closure_source_launch_reservations_no_delete",
        "closure_source_sessions", "closure_source_sessions_no_delete", "closure_source_sessions_no_update",
        "closure_sources", "closure_sources_custody_generation_forward", "closure_sources_identity_immutable",
        "closure_target_leases", "entity_cards", "idea_collection_memberships", "idea_collections",
        "idea_collections_no_delete", "idea_compatibility_mappings", "idea_compatibility_no_delete",
        "idea_compatibility_source_immutable", "idea_memberships_identity_immutable",
        "idea_memberships_no_delete", "idea_program_run_actions", "idea_program_run_actions_no_delete",
        "idea_program_run_actions_v79_validate_insert", "idea_program_run_actions_v79_validate_update",
        "idea_program_run_attempt_refs", "idea_program_run_attempt_refs_no_delete",
        "idea_program_run_attempt_refs_v79_validate_insert", "idea_program_run_attempt_refs_v79_validate_update",
        "idea_program_run_budgets", "idea_program_run_budgets_no_delete",
        "idea_program_run_budgets_v79_validate_insert", "idea_program_run_budgets_v79_validate_update",
        "idea_program_run_gates", "idea_program_run_gates_immutable", "idea_program_run_gates_no_delete",
        "idea_program_run_gates_v79_validate_insert", "idea_program_run_locks",
        "idea_program_run_locks_no_delete", "idea_program_run_locks_v79_validate_insert",
        "idea_program_run_locks_v79_validate_update", "idea_program_run_transitions",
        "idea_program_run_transitions_immutable", "idea_program_run_transitions_no_delete",
        "idea_program_run_transitions_v79_validate_insert", "idea_program_runs", "idea_program_runs_no_delete",
        "idea_program_runs_v79_validate_insert", "idea_program_runs_v79_validate_update", "idea_relationships",
        "idea_relationships_identity_immutable", "idea_relationships_no_delete", "idx_bg_queue_claimed_stale",
        "idx_bg_queue_session", "idx_bg_queue_status_type", "idx_bg_queue_work_unit",
        "idx_chain_iterations_chain_active", "idx_chain_iterations_child_exec",
        "idx_closure_output_validations_source", "idx_closure_programs_held_destination",
        "idx_closure_programs_state_updated", "idx_closure_sources_recovery", "idx_closure_sources_state",
        "idx_closure_target_leases_held", "idx_entity_cards_lookup", "idx_idea_collections_project",
        "idx_idea_compatibility_collection", "idx_idea_compatibility_idea",
        "idx_idea_compatibility_project_status", "idx_idea_memberships_active", "idx_idea_memberships_collection",
        "idx_idea_memberships_idea", "idx_idea_program_run_actions_due",
        "idx_idea_program_run_actions_expired_claim", "idx_idea_program_run_attempts_run_cursor",
        "idx_idea_program_run_gates_latest", "idx_idea_program_run_locks_requested",
        "idx_idea_program_run_locks_run_state", "idx_idea_program_run_transitions_created",
        "idx_idea_program_run_transitions_idea_event", "idx_idea_program_run_transitions_run_sequence",
        "idx_idea_program_runs_idea_created", "idx_idea_program_runs_project_status_updated",
        "idx_idea_relationships_active", "idx_idea_relationships_source", "idx_idea_relationships_target",
        "idx_issue_dispatches_active_tracker_session", "idx_issue_dispatches_session",
        "idx_issue_dispatches_tracker", "idx_recursive_artifacts_attempt", "idx_recursive_artifacts_task",
        "idx_recursive_attempts_running", "idx_recursive_attempts_session", "idx_recursive_attempts_task_phase",
        "idx_recursive_cancel_graph_open", "idx_recursive_cancel_graph_scope_status_requested",
        "idx_recursive_cancel_idempotency_key_unique", "idx_recursive_cancel_run_open",
        "idx_recursive_cancel_run_scope_status_requested", "idx_recursive_cancel_task_open",
        "idx_recursive_diff_files_diff", "idx_recursive_diff_files_graph",
        "idx_recursive_diff_summaries_artifact", "idx_recursive_diff_summaries_graph",
        "idx_recursive_diff_summaries_run", "idx_recursive_diff_summaries_validation_index",
        "idx_recursive_edges_from", "idx_recursive_edges_to", "idx_recursive_events_graph",
        "idx_recursive_events_task", "idx_recursive_graph_project", "idx_recursive_graph_quarantine",
        "idx_recursive_graph_root", "idx_recursive_graph_status", "idx_recursive_graph_topology",
        "idx_recursive_graph_workflow", "idx_recursive_injections_parent", "idx_recursive_live_attempts_graph",
        "idx_recursive_live_attempts_heartbeat_expiry", "idx_recursive_live_attempts_run",
        "idx_recursive_live_attempts_session", "idx_recursive_live_attempts_status",
        "idx_recursive_live_attempts_task", "idx_recursive_live_interrupts_cancellation",
        "idx_recursive_live_interrupts_live_attempt", "idx_recursive_live_interrupts_session",
        "idx_recursive_live_interrupts_status", "idx_recursive_live_output_validations_attempt",
        "idx_recursive_live_output_validations_digest", "idx_recursive_live_output_validations_graph",
        "idx_recursive_live_output_validations_live", "idx_recursive_live_output_validations_output_kind",
        "idx_recursive_live_output_validations_run", "idx_recursive_live_output_validations_session",
        "idx_recursive_live_output_validations_status", "idx_recursive_live_output_validations_task",
        "idx_recursive_nodes_depth", "idx_recursive_nodes_graph_status", "idx_recursive_nodes_parent",
        "idx_recursive_one_parent_edge", "idx_recursive_recovery_deferred_due",
        "idx_recursive_recovery_deferred_next_after", "idx_recursive_recovery_graph_states_state",
        "idx_recursive_recovery_pass_idempotency_key_unique",
        "idx_recursive_recovery_passes_source_context_started", "idx_recursive_recovery_passes_source_started",
        "idx_recursive_recovery_passes_started", "idx_recursive_recovery_passes_status",
        "idx_recursive_scheduler_report_steps_graph", "idx_recursive_scheduler_report_steps_run",
        "idx_recursive_scheduler_reports_artifact", "idx_recursive_scheduler_reports_graph",
        "idx_recursive_scheduler_run_events_run", "idx_recursive_scheduler_runs_active_lease",
        "idx_recursive_scheduler_runs_graph_started", "idx_recursive_scheduler_runs_lease_owner",
        "idx_recursive_scheduler_runs_live_idempotency", "idx_recursive_scheduler_runs_one_active_per_graph",
        "idx_recursive_scheduler_runs_status", "idx_recursive_test_results_artifact",
        "idx_recursive_test_results_graph", "idx_recursive_test_results_run",
        "idx_recursive_test_results_validation_index", "idx_recursive_topology_graph_links_idempotency",
        "idx_recursive_topology_graph_links_owner_key", "idx_recursive_topology_graph_links_owner_lookup",
        "idx_recursive_topology_graph_links_recovery_node",
        "idx_recursive_topology_graph_links_recovery_topology",
        "idx_recursive_topology_graph_links_recovery_workflow_execution",
        "idx_recursive_topology_graph_links_source", "idx_recursive_topology_graph_links_workflow",
        "idx_recursive_topology_graph_links_workflow_execution", "idx_recursive_topology_task_links_node",
        "idx_recursive_typed_artifact_roles_artifact", "idx_recursive_typed_artifact_roles_graph",
        "idx_recursive_typed_artifact_roles_run", "idx_recursive_typed_artifact_roles_validation",
        "integration_receipts", "integration_receipts_no_delete", "integration_receipts_no_update",
        "issue_tracker_dispatches", "recursive_cancellation_requests", "recursive_diff_files",
        "recursive_diff_summaries", "recursive_execution_artifacts", "recursive_injection_batches",
        "recursive_lifecycle_events", "recursive_live_attempts", "recursive_live_interrupts",
        "recursive_live_output_validations", "recursive_recovery_deferred_graphs",
        "recursive_recovery_graph_states", "recursive_recovery_passes", "recursive_scheduler_report_steps",
        "recursive_scheduler_reports", "recursive_scheduler_run_events", "recursive_scheduler_runs",
        "recursive_task_attempts", "recursive_task_edges", "recursive_task_graphs", "recursive_task_nodes",
        "recursive_test_results", "recursive_topology_graph_links", "recursive_topology_task_links",
        "recursive_typed_artifact_roles", "sqlite_autoindex_chain_iterations_1",
        "sqlite_autoindex_closure_cleanup_actions_1", "sqlite_autoindex_closure_cleanup_actions_2",
        "sqlite_autoindex_closure_cleanup_actions_3", "sqlite_autoindex_closure_cleanup_proofs_1",
        "sqlite_autoindex_closure_cleanup_proofs_2", "sqlite_autoindex_closure_events_1",
        "sqlite_autoindex_closure_events_2", "sqlite_autoindex_closure_events_3",
        "sqlite_autoindex_closure_evidence_1", "sqlite_autoindex_closure_evidence_2",
        "sqlite_autoindex_closure_final_gate_attempt_receipts_1",
        "sqlite_autoindex_closure_final_gate_attempt_receipts_2",
        "sqlite_autoindex_closure_gate_failure_settlements_1",
        "sqlite_autoindex_closure_gate_failure_settlements_2",
        "sqlite_autoindex_closure_gate_failure_settlements_3",
        "sqlite_autoindex_closure_gate_failure_settlements_4", "sqlite_autoindex_closure_integration_attempts_1",
        "sqlite_autoindex_closure_integration_queue_1", "sqlite_autoindex_closure_integration_queue_2",
        "sqlite_autoindex_closure_integration_queue_3", "sqlite_autoindex_closure_operator_requests_1",
        "sqlite_autoindex_closure_operator_requests_2", "sqlite_autoindex_closure_output_validations_1",
        "sqlite_autoindex_closure_output_validations_2", "sqlite_autoindex_closure_programs_1",
        "sqlite_autoindex_closure_programs_2", "sqlite_autoindex_closure_receipt_consumptions_1",
        "sqlite_autoindex_closure_receipt_consumptions_2", "sqlite_autoindex_closure_receipt_consumptions_3",
        "sqlite_autoindex_closure_source_launch_reservations_1",
        "sqlite_autoindex_closure_source_launch_reservations_2",
        "sqlite_autoindex_closure_source_launch_reservations_3",
        "sqlite_autoindex_closure_source_launch_reservations_4",
        "sqlite_autoindex_closure_source_launch_reservations_5",
        "sqlite_autoindex_closure_source_launch_reservations_6",
        "sqlite_autoindex_closure_source_launch_reservations_7",
        "sqlite_autoindex_closure_source_launch_reservations_8",
        "sqlite_autoindex_closure_source_launch_reservations_9", "sqlite_autoindex_closure_source_sessions_1",
        "sqlite_autoindex_closure_source_sessions_2", "sqlite_autoindex_closure_source_sessions_3",
        "sqlite_autoindex_closure_sources_1", "sqlite_autoindex_closure_sources_2",
        "sqlite_autoindex_closure_sources_3", "sqlite_autoindex_closure_sources_4",
        "sqlite_autoindex_closure_sources_5", "sqlite_autoindex_closure_sources_6",
        "sqlite_autoindex_closure_sources_7", "sqlite_autoindex_closure_target_leases_1",
        "sqlite_autoindex_entity_cards_1", "sqlite_autoindex_entity_cards_2",
        "sqlite_autoindex_idea_collection_memberships_1", "sqlite_autoindex_idea_collections_1",
        "sqlite_autoindex_idea_collections_2", "sqlite_autoindex_idea_collections_3",
        "sqlite_autoindex_idea_compatibility_mappings_1", "sqlite_autoindex_idea_compatibility_mappings_2",
        "sqlite_autoindex_idea_program_run_actions_1", "sqlite_autoindex_idea_program_run_actions_2",
        "sqlite_autoindex_idea_program_run_actions_3", "sqlite_autoindex_idea_program_run_attempt_refs_1",
        "sqlite_autoindex_idea_program_run_attempt_refs_2", "sqlite_autoindex_idea_program_run_attempt_refs_3",
        "sqlite_autoindex_idea_program_run_budgets_1", "sqlite_autoindex_idea_program_run_gates_1",
        "sqlite_autoindex_idea_program_run_gates_2", "sqlite_autoindex_idea_program_run_gates_3",
        "sqlite_autoindex_idea_program_run_locks_1", "sqlite_autoindex_idea_program_run_locks_2",
        "sqlite_autoindex_idea_program_run_transitions_1", "sqlite_autoindex_idea_program_run_transitions_2",
        "sqlite_autoindex_idea_program_run_transitions_3", "sqlite_autoindex_idea_program_run_transitions_4",
        "sqlite_autoindex_idea_program_runs_1", "sqlite_autoindex_idea_program_runs_2",
        "sqlite_autoindex_idea_program_runs_3", "sqlite_autoindex_idea_relationships_1",
        "sqlite_autoindex_integration_receipts_1", "sqlite_autoindex_issue_tracker_dispatches_1",
        "sqlite_autoindex_recursive_cancellation_requests_1", "sqlite_autoindex_recursive_diff_files_1",
        "sqlite_autoindex_recursive_diff_files_2", "sqlite_autoindex_recursive_diff_summaries_1",
        "sqlite_autoindex_recursive_injection_batches_1", "sqlite_autoindex_recursive_live_attempts_1",
        "sqlite_autoindex_recursive_live_attempts_2", "sqlite_autoindex_recursive_live_attempts_3",
        "sqlite_autoindex_recursive_live_interrupts_1", "sqlite_autoindex_recursive_live_interrupts_2",
        "sqlite_autoindex_recursive_live_output_validations_1",
        "sqlite_autoindex_recursive_live_output_validations_2",
        "sqlite_autoindex_recursive_recovery_deferred_graphs_1",
        "sqlite_autoindex_recursive_recovery_graph_states_1", "sqlite_autoindex_recursive_recovery_passes_1",
        "sqlite_autoindex_recursive_scheduler_report_steps_1", "sqlite_autoindex_recursive_scheduler_reports_1",
        "sqlite_autoindex_recursive_scheduler_reports_2", "sqlite_autoindex_recursive_scheduler_runs_1",
        "sqlite_autoindex_recursive_task_attempts_1", "sqlite_autoindex_recursive_task_attempts_2",
        "sqlite_autoindex_recursive_task_edges_1", "sqlite_autoindex_recursive_task_graphs_1",
        "sqlite_autoindex_recursive_task_nodes_1", "sqlite_autoindex_recursive_test_results_1",
        "sqlite_autoindex_recursive_topology_graph_links_1", "sqlite_autoindex_recursive_topology_task_links_1",
        "sqlite_autoindex_recursive_topology_task_links_2", "sqlite_autoindex_recursive_typed_artifact_roles_1",
        "uidx_idea_program_run_actions_one_active", "uidx_idea_program_run_attempts_model_invocation",
        "uidx_idea_program_run_attempts_session", "uidx_idea_program_run_locks_held",
        "uidx_idea_program_runs_one_nonterminal_idea",
    ]),
    // #8346: the operator message state admits `undeliverable` and gains its reason.
    (224, &["operator_messages", "operator_messages_rebuild_old", "operator_messages_fifo", "operator_messages_one_dispatching"]),
    // #7763: the ledger row gains cache writes by TTL and their resume baselines.
    (211, &["model_invocations"]),
    // #7504: the ledger row gains the Harness request-front columns.
    (210, &["model_invocations"]),
    // #7219: the queue entry gains its enqueue-time provenance document.
    (207, &["rolling_queue_entries"]),
    // Hub #6143: the review forward trigger gains one admitted continuation shape.
    (206, &["manager_review_assignments_v121_forward"]),
    (198, &["operator_todos"]),
    (193, &["rolling_queue_entries"]),
    (192, &["standing_directives"]),
    (185, &["rolling_queue_entries"]),
    // #1909: the Deleted-owner status constraint rebuilds the items table.
    (168, &["source_worktree_settlement_items"]),
    // #2012: the launch record gains its worker scope.
    (169, &["provider_turn_custody"]),
    // #2021: the appointment row gains its seat-handoff reference.
    (170, &["manager_portfolio_appointments"]),
    // RSI-RELEASED-MIGRATION-BEGIN: v171-settlement-altered-objects
    // #2098: one audited exception for pre-removal proof fences.
    (171, &["source_worktree_settlement_items_forward_phase", "source_worktree_settlement_items_terminal"]),
    // RSI-RELEASED-MIGRATION-END: v171-settlement-altered-objects
    // RSI-RELEASED-MIGRATION-BEGIN: v172-settlement-completion-altered-objects
    (172, &["source_worktree_settlement_items_forward_phase", "source_worktree_settlement_items_terminal", "source_worktree_settlement_current_runs"]),
    // RSI-RELEASED-MIGRATION-END: v172-settlement-completion-altered-objects
    // RSI-RELEASED-MIGRATION-BEGIN: v173-settlement-untouched-altered-objects
    (173, &["settlement_completion_retries_insert"]),
    // RSI-RELEASED-MIGRATION-END: v173-settlement-untouched-altered-objects
    // RSI-RELEASED-MIGRATION-BEGIN: v175-session-health-altered-objects
    // #2050: the dependency-health evidence view moves to the V175 relevance classifier.
    (175, &["source_worktree_session_dependency_evidence_v120"]),
    // RSI-RELEASED-MIGRATION-END: v175-session-health-altered-objects
    // #2384: provenance stays retained except inside the cold-archive move transaction.
    (176, &["conversation_event_provenance_no_delete"]),
    // RSI-RELEASED-MIGRATION-BEGIN: v180-deploy-request-identity-altered-objects
    // #1572: the deploy table is rebuilt with an immutable request identity.
    (
        180,
        &[
            "agent_deploys",
            "agent_deploys_one_live",
            "agent_deploys_no_delete",
            "agent_deploys_terminal_immutable",
        ],
    ),
    // RSI-RELEASED-MIGRATION-END: v180-deploy-request-identity-altered-objects
    (182, &["topologies", "sqlite_autoindex_topologies_2"]),
    // #3181: the jobs table is rebuilt to admit the `bench` kind.
    (187, &["agent_jobs", "agent_jobs_owner_key", "agent_jobs_by_state", "agent_jobs_by_owner", "agent_jobs_no_delete", "agent_jobs_terminal_immutable", "agent_jobs_rebuild_old"]),
    (221, &["provider_rate_limit_windows"]),
];

/// Names of the objects altered by migrations above `version`.
#[cfg(test)]
pub(crate) fn migration_altered_objects_above(
    version: i32,
) -> std::collections::BTreeSet<&'static str> {
    assert!(
        version >= MIGRATION_ALTERED_OBJECTS_COMPLETE_ABOVE,
        "MIGRATION_ALTERED_OBJECTS is complete only above V{MIGRATION_ALTERED_OBJECTS_COMPLETE_ABOVE}; \
         backfill the versions above V{version} in migrations/altered_objects.rs and lower \
         MIGRATION_ALTERED_OBJECTS_COMPLETE_ABOVE"
    );
    MIGRATION_ALTERED_OBJECTS
        .iter()
        .filter(|(altered_in, _)| *altered_in > version)
        .flat_map(|(_, objects)| objects.iter().copied())
        .collect()
}

/// `(name, sql)` of every `sqlite_master` row, by name.
#[cfg(test)]
pub(crate) fn catalog_sql_by_name(connection: &Connection) -> Vec<(String, String)> {
    connection
        .prepare("SELECT name,COALESCE(sql,'') FROM sqlite_master ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// After a store rewound to `rewound_to` (`old_catalog` taken there) is replayed
/// to the head: every pre-existing object keeps its exact SQL, except an object
/// a later migration alters (the table above), which must equal the head catalog.
#[cfg(test)]
pub(crate) fn assert_catalog_preserved_across_replay(
    old_catalog: &[(String, String)],
    replayed: &Connection,
    rewound_to: i32,
) {
    let altered = migration_altered_objects_above(rewound_to);
    let head = Store::open_in_memory().unwrap();
    let head_catalog = catalog_sql_by_name(&head.conn);
    let replayed_catalog = catalog_sql_by_name(replayed);
    for (name, old_sql) in old_catalog {
        let actual = replayed_catalog
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, sql)| sql);
        // A replaced constraint can remove an implicit index altogether.
        if actual.is_none() && altered.contains(name.as_str()) {
            assert!(
                head_catalog.iter().all(|(candidate, _)| candidate != name),
                "replay dropped an object the head retains: {name}"
            );
            continue;
        }
        let actual = actual.unwrap_or_else(|| panic!("replay dropped catalog object {name}"));
        if altered.contains(name.as_str()) {
            let head_sql = head_catalog
                .iter()
                .find(|(candidate, _)| candidate == name)
                .map(|(_, sql)| sql);
            assert!(
                actual == old_sql || Some(actual) == head_sql,
                "altered object {name} is neither unchanged nor the head catalog after replay"
            );
        } else {
            assert_eq!(
                actual, old_sql,
                "catalog object {name} changed across replay but no migration above \
                 V{rewound_to} lists it in MIGRATION_ALTERED_OBJECTS"
            );
        }
    }
}
