// rsi-migration: additive
/// #5432 (#5430 K1): an Issue's operator-set board position. `rank` is a
/// lexicographic fractional rank over `[0-9a-z]` that never ends in `0`, so a
/// new rank always fits strictly between two neighbours and a move writes this
/// one row, never a renumbering. `stage` is the operator's Backlog/Ready choice
/// for an Open card. An Issue with no row (every Issue at upgrade) reads its
/// derived default: rank by priority then display number, stage by priority,
/// so the board needs no backfill and Issues created later order the same way.
/// Rows are never deleted (Issues are append-only).
///
/// Two new indexes keep the board read independent of retained history
/// (#5459): `issue_board_operation_binding` finds an Issue's newest launch in
/// one index step instead of ranking every launch in the project, and
/// `issue_board_closed_window` reads only the Closed Issues inside the Done
/// window instead of every Closed Issue. Both are new objects; no existing
/// table or index changes.
impl Store {
    fn migrate_v194(&self, version: i32) -> Result<()> {
        if version < 194 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE issue_board_positions (
                    issue_id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(issue_id)),
                    project_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(project_id)),
                    rank TEXT CHECK(rank IS NULL OR (length(rank) BETWEEN 1 AND 255
                        AND rank NOT GLOB '*[^0-9a-z]*' AND substr(rank,-1)<>'0')),
                    stage TEXT CHECK(stage IS NULL OR stage IN ('backlog','ready')),
                    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
                    CHECK(rank IS NOT NULL OR stage IS NOT NULL),
                    FOREIGN KEY(issue_id, project_id) REFERENCES issues(id, project_id) ON DELETE RESTRICT
                );
                CREATE INDEX issue_board_operation_binding ON harness_manager_v2_operations(
                    json_extract(payload_json,'$.issue_binding.issue_id')) WHERE kind='lifecycle_action'
                    AND json_extract(payload_json,'$.issue_binding.issue_id') IS NOT NULL;
                CREATE INDEX issue_board_closed_window ON issues(project_id, status, archived_at, closed_at);",
            )?;
            tx.pragma_update(None, "user_version", 194)?;
            tx.commit()?;
        }
        Ok(())
    }
}
