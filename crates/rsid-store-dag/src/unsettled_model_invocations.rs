//! #2528: the durable record a bounded shutdown leaves for the next boot.
//!
//! Model-call settlement waits for every live producer to quiesce before the
//! daemon exits. A producer that never finishes (a turn the daemon itself
//! refuses to serve) must not hold the restart forever, so past a deadline the
//! shutdown records the invocations that were still running here and exits.
//! The next boot reconciles them (`reconcile_running_model_invocations`) and
//! then closes this record, so an operator can see which invocations a
//! shutdown abandoned and that the boot settled them.

use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// `daemon_settings` key of the record.
pub const UNSETTLED_MODEL_INVOCATIONS_KEY: &str = "shutdown.unsettled_model_invocations";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsettledModelInvocationsRecord {
    /// The incarnation that gave up waiting.
    pub boot_id: Uuid,
    pub recorded_at: String,
    pub invocation_ids: Vec<Uuid>,
    /// Set by the boot that reconciled the invocations.
    #[serde(default)]
    pub recovered_at: Option<String>,
}

/// One recorded invocation as the recovering boot found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredUnsettledInvocation {
    pub invocation_id: Uuid,
    /// `None` when the row no longer exists.
    pub status: Option<String>,
}

#[rsid_store_ext::store_ext(UnsettledInvocationStore)]
impl Store {
    /// Admitted invocations a provider turn still owns.
    pub fn running_model_invocation_ids(&self) -> Result<Vec<Uuid>> {
        let mut statement = self.conn.prepare(
            "SELECT id FROM model_invocations
             WHERE admission_status = 'admitted'
               AND status IN ('running', 'cancellation_requested')
             ORDER BY created_at, id",
        )?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|id| {
                Uuid::parse_str(&id).map_err(|error| {
                    DaemonError::Store(format!("invalid running invocation id {id}: {error}"))
                })
            })
            .collect()
    }

    /// Record the invocations still running when a shutdown stops waiting for
    /// them. Returns the recorded ids (empty records nothing).
    pub fn record_unsettled_model_invocations(&self, boot_id: Uuid) -> Result<Vec<Uuid>> {
        let invocation_ids = self.running_model_invocation_ids()?;
        if invocation_ids.is_empty() {
            return Ok(invocation_ids);
        }
        let record = UnsettledModelInvocationsRecord {
            boot_id,
            recorded_at: Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            invocation_ids: invocation_ids.clone(),
            recovered_at: None,
        };
        let value = serde_json::to_string(&record)
            .map_err(|error| DaemonError::Store(format!("unsettled record: {error}")))?;
        self.set_daemon_setting(UNSETTLED_MODEL_INVOCATIONS_KEY, &value)?;
        Ok(invocation_ids)
    }

    /// The record a previous incarnation left, if it is still open.
    pub fn open_unsettled_model_invocations(
        &self,
    ) -> Result<Option<UnsettledModelInvocationsRecord>> {
        let Some(raw) = self.get_daemon_setting(UNSETTLED_MODEL_INVOCATIONS_KEY)? else {
            return Ok(None);
        };
        let record: UnsettledModelInvocationsRecord = serde_json::from_str(&raw)
            .map_err(|error| DaemonError::Store(format!("unsettled record unreadable: {error}")))?;
        Ok(record.recovered_at.is_none().then_some(record))
    }

    /// Boot recovery. Call it after `reconcile_running_model_invocations`: it
    /// reports each recorded invocation's current status, and closes the record
    /// only when none of them is still running. A still-running one stays open
    /// (the next boot reports it again) because nothing has settled it.
    pub fn recover_recorded_unsettled_model_invocations(
        &self,
    ) -> Result<Vec<RecoveredUnsettledInvocation>> {
        let Some(mut record) = self.open_unsettled_model_invocations()? else {
            return Ok(Vec::new());
        };
        let mut recovered = Vec::with_capacity(record.invocation_ids.len());
        for invocation_id in &record.invocation_ids {
            let status = self
                .conn
                .query_row(
                    "SELECT status FROM model_invocations WHERE id = ?1",
                    params![invocation_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })?;
            recovered.push(RecoveredUnsettledInvocation {
                invocation_id: *invocation_id,
                status,
            });
        }
        let still_running = recovered.iter().any(|entry| {
            matches!(
                entry.status.as_deref(),
                Some("running" | "cancellation_requested")
            )
        });
        if !still_running {
            record.recovered_at = Some(Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true));
            let value = serde_json::to_string(&record)
                .map_err(|error| DaemonError::Store(format!("unsettled record: {error}")))?;
            self.set_daemon_setting(UNSETTLED_MODEL_INVOCATIONS_KEY, &value)?;
        }
        Ok(recovered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::model_control::{ModelInvocationPurpose, ModelTier};
    use rsid_store::model_control::ModelAdmissionRequest;
    use rsid_store::model_control::registry::lookup;
    use rsid_store::store::StoreAdmissionOutcome;

    fn request(
        purpose: ModelInvocationPurpose,
        dedup_key: &str,
        session_id: Uuid,
    ) -> ModelAdmissionRequest {
        ModelAdmissionRequest {
            explicit_endpoint: false,
            purpose,
            provider: Some("Codex".to_string()),
            model: Some("gpt-5.4".to_string()),
            backend: Some("Codex".to_string()),
            effort: Some("high".to_string()),
            trigger: "test".to_string(),
            owner: rsi_common::model_control::InvocationOwner {
                session_id: Some(session_id),
                ..Default::default()
            },
            dedup_key: Some(dedup_key.to_string()),
            request_fingerprint: Some("sha256:test".to_string()),
            parent_invocation_id: None,
            retry_of_invocation_id: None,
            expected_usage: Some(rsid_store::model_control::ExpectedUsage {
                input_tokens: 100,
                output_tokens: 40,
                cache_creation_tokens: 10,
                cache_read_tokens: 5,
                reasoning_tokens: 0,
                embedding_input_count: 0,
                wall_time_ms: 100,
            }),
            baseline_input_tokens: 100,
            baseline_output_tokens: 20,
            baseline_cache_creation_tokens: 10,
            baseline_cache_read_tokens: 5,
            baseline_reasoning_tokens: 0,
            baseline_embedding_input_count: 0,
            baseline_wall_time_ms: 50,
        }
    }

    /// #2528 (c): a shutdown that gave up on a live producer records the
    /// invocation; the next boot reconciles it and closes the record.
    #[test]
    fn recorded_unsettled_invocation_is_recovered_on_boot_2528() {
        let store = Store::open_in_memory().expect("store");
        let registry = lookup(ModelInvocationPurpose::SessionLaunchFresh)
            .copied()
            .expect("registry");
        let invocation_id = match store
            .admit_model_invocation(
                Uuid::new_v4(),
                registry,
                ModelTier::Premium,
                &request(
                    ModelInvocationPurpose::SessionLaunchFresh,
                    "unsettled-shutdown",
                    Uuid::new_v4(),
                ),
            )
            .expect("admit")
        {
            StoreAdmissionOutcome::Admitted(id) => id,
            other => panic!("unexpected admission: {other:?}"),
        };
        assert_eq!(store.open_unsettled_model_invocations().unwrap(), None);

        // The shutdown past its deadline: the running invocation is recorded.
        let boot = Uuid::new_v4();
        assert_eq!(
            store.record_unsettled_model_invocations(boot).unwrap(),
            vec![invocation_id]
        );
        let open = store
            .open_unsettled_model_invocations()
            .unwrap()
            .expect("record is open");
        assert_eq!(open.boot_id, boot);
        assert_eq!(open.invocation_ids, vec![invocation_id]);

        // Boot: before reconciliation the invocation is still running, so the
        // record stays open; after it, the invocation is settled and the record
        // closes.
        let before = store
            .recover_recorded_unsettled_model_invocations()
            .unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].status.as_deref(), Some("running"));
        assert!(store.open_unsettled_model_invocations().unwrap().is_some());
        store.reconcile_running_model_invocations().unwrap();
        let after = store
            .recover_recorded_unsettled_model_invocations()
            .unwrap();
        assert_eq!(after[0].invocation_id, invocation_id);
        assert_eq!(after[0].status.as_deref(), Some("failed"));
        assert_eq!(store.open_unsettled_model_invocations().unwrap(), None);
        assert!(
            store
                .recover_recorded_unsettled_model_invocations()
                .unwrap()
                .is_empty()
        );
        // Nothing running records nothing.
        assert!(
            store
                .record_unsettled_model_invocations(boot)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.open_unsettled_model_invocations().unwrap(), None);
    }
}
