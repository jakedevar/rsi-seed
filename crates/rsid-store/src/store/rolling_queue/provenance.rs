//! #7219: the enqueue-time provenance document of a queue entry (producing
//! session, `scoped_test` receipt, changed files, line counts, crates).
//!
//! Observation only: the column is read by `AgentListRollingQueue {fields:
//! full}` and by replays of queue history, never by admission, batching or the
//! gate. It is written by the entry's own insert (`QueueVerdict::provenance_json`
//! in `enqueue_rolling_queue_source_verified`, #7244), in the same transaction,
//! so an entry never exists without its record; a replay keeps the first one.

use super::*;
use rsi_common::rolling_queue::QueueProvenanceV1;

impl Store {
    /// The provenance recorded for `id`, `None` for an entry that has none.
    pub fn rolling_queue_provenance(&self, id: Uuid) -> Result<Option<QueueProvenanceV1>> {
        read(&self.conn, id)
    }
}

/// One entry's provenance; an unreadable document reads as none.
pub(super) fn read(conn: &rusqlite::Connection, id: Uuid) -> Result<Option<QueueProvenanceV1>> {
    let stored: Option<Option<String>> = conn
        .query_row(
            "SELECT provenance_json FROM rolling_queue_entries WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .flatten()
        .and_then(|text| serde_json::from_str(&text).ok()))
}

#[cfg(test)]
mod tests {
    /// #7219/#7244: the provenance document is part of the entry's own insert
    /// (the entry is readable with it the moment the insert returns), a replay
    /// keeps the first record, and only a `full` listing reads it back.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn provenance_is_stored_by_the_entry_insert_and_read_back_by_a_full_listing_7244() {
        use crate::store::Store;
        use crate::store::rolling_queue::NewQueueEntry;
        use chrono::Utc;
        use rsi_common::rolling_queue::provenance::{QueueDiffStatV1, QueueScopedTestV1};
        use rsi_common::rolling_queue::{
            AgentListRollingQueueRequestV1, QueueProvenanceV1, QueueVerdict, RollingQueueBinding,
            RollingQueueFieldsV1, RollingQueueGate,
        };
        use uuid::Uuid;

        let store = Store::open_in_memory().expect("in-memory store");
        let seat = Uuid::new_v4();
        let enqueue = |commit: char, provenance_json: Option<&str>| {
            let new = NewQueueEntry {
                project_id: None,
                repo_path: "/tmp/repo".into(),
                source_commit: commit.to_string().repeat(40),
                source_session_id: seat,
                owner_epic_id: None,
                binding: RollingQueueBinding::Unbound,
                work_key: None,
                migration_version: None,
                hot_files: Vec::new(),
                test_filters: vec!["rsid=rolling_queue".into()],
                fixes_tests: Vec::new(),
                idempotency_key: format!("key-{commit}"),
            };
            store
                .enqueue_rolling_queue_source_verified(
                    &new,
                    None,
                    None,
                    false,
                    None,
                    &[],
                    None,
                    false,
                    RollingQueueGate::Rsi,
                    None,
                    QueueVerdict {
                        provenance_json,
                        ..QueueVerdict::default()
                    },
                    Utc::now(),
                )
                .unwrap()
                .0
                .id
        };
        let list = |full: bool| {
            store
                .list_rolling_queue_for_agent(
                    seat,
                    &AgentListRollingQueueRequestV1 {
                        fields: full.then_some(RollingQueueFieldsV1::Full),
                        limit: Some(100),
                        ..Default::default()
                    },
                )
                .unwrap()
                .0
        };

        let bare = enqueue('a', None);
        assert_eq!(store.rolling_queue_provenance(bare).unwrap(), None);
        let provenance = QueueProvenanceV1 {
            producer_session_id: Some(Uuid::new_v4()),
            scoped_test: Some(QueueScopedTestV1 {
                job_id: Uuid::new_v4(),
                job_owner_session_id: Some(Uuid::new_v4()),
                verdict: "green".into(),
                receipt_head: Some("a".repeat(40)),
                exit_code: Some(0),
            }),
            diff: Some(QueueDiffStatV1::parse_numstat(
                "3\t1\tcrates/rsid/src/a.rs\n-\t-\tdocs/x.png\n",
            )),
            ..QueueProvenanceV1::default()
        };
        let json = serde_json::to_string(&provenance).unwrap();
        let recorded = enqueue('b', Some(&json));
        assert_eq!(
            store.rolling_queue_provenance(recorded).unwrap(),
            Some(provenance.clone())
        );
        let full = list(true);
        let row = full.iter().find(|entry| entry.id == recorded).unwrap();
        assert_eq!(row.provenance.as_ref(), Some(&provenance));
        // The compact read never carries it.
        assert!(list(false).iter().all(|entry| entry.provenance.is_none()));

        // A replay of the key keeps the first record and writes nothing.
        let other = QueueProvenanceV1 {
            producer_unavailable: Some("satellite_report".into()),
            ..QueueProvenanceV1::default()
        };
        let other_json = serde_json::to_string(&other).unwrap();
        assert_eq!(enqueue('b', Some(&other_json)), recorded);
        assert_eq!(
            store.rolling_queue_provenance(recorded).unwrap(),
            Some(provenance)
        );
        // Settling an entry never adds a record.
        store
            .cancel_rolling_queue_entry_for_agent(seat, bare, None, Utc::now())
            .unwrap();
        assert_eq!(store.rolling_queue_provenance(bare).unwrap(), None);
    }
}
