//! #8838: copies of `rsid-store` queue statements: the protected-DML audit resolves SQL within one crate only.

pub(crate) const ENTRY_COLUMNS: &str = "sequence, id, project_id, repo_path, source_commit, source_session_id, owner_epic_id, binding, work_key, migration_version, hot_files_json, test_filters_json, state, outcome_json, enqueued_at, finished_at, wake_session_id, batch_id, issue, json_quote(gate), coalesce(cargo_selection_json, 'null'), CASE WHEN json_valid(provenance_json) THEN CASE json_type(provenance_json, '$.claim') WHEN 'object' THEN json_extract(provenance_json, '$.claim') END END";

pub(crate) const PUBLISHED_ENTRIES_SQL: &str = "SELECT sequence, id, project_id, repo_path, source_commit, source_session_id, owner_epic_id, binding, work_key, migration_version, hot_files_json, test_filters_json, state, outcome_json, enqueued_at, finished_at, wake_session_id, batch_id, issue, json_quote(gate), coalesce(cargo_selection_json, 'null'), CASE WHEN json_valid(provenance_json) THEN CASE json_type(provenance_json, '$.claim') WHEN 'object' THEN json_extract(provenance_json, '$.claim') END END FROM rolling_queue_entries \
     WHERE project_id=?1 AND state='published' AND (?3 OR batch_id IS NOT NULL) \
       AND (?4 IS NULL OR finished_at IS NULL OR finished_at >= ?4) \
     ORDER BY sequence DESC LIMIT ?2";

pub(crate) const NEWEST_QA_RECEIPT_IN_SQL: &str =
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

#[cfg(test)]
mod tests {
    #[test]
    fn copies_match_rsid_store() {
        assert_eq!(
            super::ENTRY_COLUMNS,
            rsid_store::store::rolling_queue::ENTRY_COLUMNS
        );
        assert_eq!(
            super::PUBLISHED_ENTRIES_SQL,
            rsid_store::store::rolling_queue::PUBLISHED_ENTRIES_SQL
        );
        assert_eq!(
            super::NEWEST_QA_RECEIPT_IN_SQL,
            rsid_store::store::rolling_queue::NEWEST_QA_RECEIPT_IN_SQL
        );
    }
}
