use super::Store;
use crate::error::{DaemonError, Result};
use rusqlite::{Transaction, TransactionBehavior};

// RSI-RELEASED-MIGRATION-BEGIN: migration-allocation-catalog
const CATALOG: &str = "CREATE TABLE migration_allocation_repositories (
    repository TEXT PRIMARY KEY CHECK(length(repository)>0 AND length(CAST(repository AS BLOB))<=1024),
    remote_tip TEXT NOT NULL CHECK(length(remote_tip)=40 AND remote_tip=lower(remote_tip) AND remote_tip NOT GLOB '*[^0-9a-f]*'),
    landed_version INTEGER NOT NULL CHECK(landed_version>=0 AND landed_version<2147483647),
    row_version INTEGER NOT NULL CHECK(row_version>0),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at))
);
CREATE TABLE migration_allocation_claims (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE CHECK(rsi_uuid_is_canonical(id)),
    repository TEXT NOT NULL REFERENCES migration_allocation_repositories(repository) ON DELETE RESTRICT,
    source_commit TEXT NOT NULL CHECK(length(source_commit)=40 AND source_commit=lower(source_commit) AND source_commit NOT GLOB '*[^0-9a-f]*'),
    work_key TEXT NOT NULL CHECK(length(work_key)>0 AND length(CAST(work_key AS BLOB))<=256),
    epic_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(epic_id)),
    assigned_version INTEGER NOT NULL CHECK(assigned_version>0 AND assigned_version<=2147483647),
    state TEXT NOT NULL CHECK(state IN ('active','publishing','reassigning','released','expired','consumed')),
    remote_tip TEXT NOT NULL CHECK(length(remote_tip)=40 AND remote_tip=lower(remote_tip) AND remote_tip NOT GLOB '*[^0-9a-f]*'),
    candidate_commit TEXT CHECK(candidate_commit IS NULL OR (length(candidate_commit)=40 AND candidate_commit=lower(candidate_commit) AND candidate_commit NOT GLOB '*[^0-9a-f]*')),
    expires_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(expires_at)),
    row_version INTEGER NOT NULL CHECK(row_version>0),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at))
);
CREATE UNIQUE INDEX migration_allocation_live_version ON migration_allocation_claims(repository,assigned_version) WHERE state IN ('active','publishing');
CREATE UNIQUE INDEX migration_allocation_live_source ON migration_allocation_claims(repository,source_commit) WHERE state IN ('active','publishing');
CREATE INDEX migration_allocation_order ON migration_allocation_claims(repository,state,sequence);
CREATE TABLE migration_allocation_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repository TEXT NOT NULL REFERENCES migration_allocation_repositories(repository) ON DELETE RESTRICT,
    claim_id TEXT REFERENCES migration_allocation_claims(id) ON DELETE RESTRICT,
    action TEXT NOT NULL,
    old_version INTEGER,
    new_version INTEGER,
    old_source_commit TEXT,
    new_source_commit TEXT,
    detail_json TEXT CHECK(detail_json IS NULL OR json_valid(detail_json)),
    request_key TEXT NOT NULL,
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at))
);
CREATE INDEX migration_allocation_events_by_repo ON migration_allocation_events(repository,id);
CREATE TABLE migration_allocation_operations (
    repository TEXT NOT NULL REFERENCES migration_allocation_repositories(repository) ON DELETE RESTRICT,
    idempotency_key TEXT NOT NULL,
    request_json TEXT NOT NULL CHECK(json_valid(request_json)),
    receipt_json TEXT NOT NULL CHECK(json_valid(receipt_json)),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    PRIMARY KEY(repository,idempotency_key)
);
CREATE TRIGGER migration_allocation_claims_no_delete BEFORE DELETE ON migration_allocation_claims BEGIN SELECT RAISE(ABORT,'migration allocation claims are append only'); END;
CREATE TRIGGER migration_allocation_events_no_update BEFORE UPDATE ON migration_allocation_events BEGIN SELECT RAISE(ABORT,'migration allocation events are immutable'); END;
CREATE TRIGGER migration_allocation_events_no_delete BEFORE DELETE ON migration_allocation_events BEGIN SELECT RAISE(ABORT,'migration allocation events are append only'); END;
CREATE TRIGGER migration_allocation_operations_no_update BEFORE UPDATE ON migration_allocation_operations BEGIN SELECT RAISE(ABORT,'migration allocation operations are immutable'); END;
CREATE TRIGGER migration_allocation_operations_no_delete BEFORE DELETE ON migration_allocation_operations BEGIN SELECT RAISE(ABORT,'migration allocation operations are append only'); END;";
// RSI-RELEASED-MIGRATION-END: migration-allocation-catalog

// RSI-RELEASED-MIGRATION-BEGIN: migration-allocation-migration
pub(crate) fn apply_migration(store: &Store, version: i32) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let prior: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if prior != version - 1 {
        return Err(DaemonError::Store(format!(
            "migration allocation requires V{}, found V{prior}",
            version - 1
        )));
    }
    tx.execute_batch(CATALOG)?;
    tx.pragma_update(None, "user_version", version)?;
    tx.commit()?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: migration-allocation-migration

pub(crate) use rsid_store_archive::store::migration_allocation::{
    MigrationAllocationChange, MigrationAllocationRequest, migration_allocation_apply,
};
pub use rsid_store_archive::store::migration_allocation::{
    MigrationAllocationClaim, MigrationAllocationHead, migration_allocation_view,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn v137_replay_installs_the_allocation_catalog() {
        let store = Store::open_test_schema_at(std::path::Path::new(":memory:"), 136).unwrap();
        apply_migration(&store, 137).unwrap();
        assert_eq!(store.schema_user_version().unwrap(), 137);
        assert_eq!(
            migration_allocation_view(&store.conn, "repo").unwrap(),
            (None, Vec::new())
        );
    }
}
