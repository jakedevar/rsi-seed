// #9105: the durable evidence-only launch record every continuation gate asks, never the tool policy.
use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::bench_profile::EvidenceOnly;
use rusqlite::OptionalExtension;
use uuid::Uuid;

impl Store {
    pub fn insert_session_evidence_only(
        &self,
        session_id: Uuid,
        spec: EvidenceOnly,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let allowance = spec.stored_allowance().ok_or_else(|| {
            DaemonError::InvalidParam(format!(
                "{}:max_call_micro_usd",
                rsi_common::bench_profile::EVIDENCE_ONLY_CONFLICT
            ))
        })?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO session_evidence_only(session_id, max_call_micro_usd, created_at) \
             VALUES (?1, ?2, ?3)",
            rusqlite::params![
                session_id.to_string(),
                allowance,
                now.to_rfc3339_opts(SecondsFormat::Nanos, true)
            ],
        )?;
        Ok(inserted == 1)
    }

    pub fn get_session_evidence_only(&self, session_id: Uuid) -> Result<Option<EvidenceOnly>> {
        let allowance: Option<i64> = self
            .conn
            .query_row(
                "SELECT max_call_micro_usd FROM session_evidence_only WHERE session_id=?1",
                [session_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        allowance
            .map(|value| {
                u64::try_from(value)
                    .map(|max_call_micro_usd| EvidenceOnly { max_call_micro_usd })
                    .map_err(|_| DaemonError::Store("corrupt session evidence-only row".into()))
            })
            .transpose()
    }

    pub fn session_is_evidence_only(&self, session_id: Uuid) -> Result<bool> {
        Ok(self.get_session_evidence_only(session_id)?.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_session(store: &Store) -> Uuid {
        let id = Uuid::new_v4();
        let session =
            crate::test_support::test_session(id, std::path::PathBuf::from("/tmp/evidence"));
        store.insert_session(&session).unwrap();
        id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_session_is_evidence_only_only_when_a_launch_recorded_it_9105() {
        let store = Store::open_in_memory().unwrap();
        let recorded = seed_session(&store);
        let ordinary = seed_session(&store);
        assert!(
            store
                .insert_session_evidence_only(
                    recorded,
                    EvidenceOnly {
                        max_call_micro_usd: 7
                    },
                    Utc::now()
                )
                .unwrap()
        );
        assert!(store.session_is_evidence_only(recorded).unwrap());
        assert_eq!(
            store.get_session_evidence_only(recorded).unwrap(),
            Some(EvidenceOnly {
                max_call_micro_usd: 7
            })
        );
        assert!(!store.session_is_evidence_only(ordinary).unwrap());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_first_record_wins_and_the_row_cannot_change_9105() {
        let store = Store::open_in_memory().unwrap();
        let id = seed_session(&store);
        let first = EvidenceOnly {
            max_call_micro_usd: 5,
        };
        assert!(
            store
                .insert_session_evidence_only(id, first, Utc::now())
                .unwrap()
        );
        assert!(
            !store
                .insert_session_evidence_only(
                    id,
                    EvidenceOnly {
                        max_call_micro_usd: 9
                    },
                    Utc::now()
                )
                .unwrap()
        );
        assert_eq!(store.get_session_evidence_only(id).unwrap(), Some(first));
        assert!(
            store
                .conn
                .execute("UPDATE session_evidence_only SET max_call_micro_usd=1", [])
                .is_err()
        );
        assert!(
            store
                .conn
                .execute("DELETE FROM session_evidence_only", [])
                .is_err()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_allowance_past_the_stored_range_is_refused_9105() {
        let store = Store::open_in_memory().unwrap();
        let id = seed_session(&store);
        let error = store
            .insert_session_evidence_only(
                id,
                EvidenceOnly {
                    max_call_micro_usd: u64::MAX,
                },
                Utc::now(),
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("evidence_only_conflict:max_call_micro_usd"),
            "{error}"
        );
        assert!(!store.session_is_evidence_only(id).unwrap());
    }
}
