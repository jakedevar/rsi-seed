//! Store admission ports; ticket policy and accounting live in sibling crates.
use crate::error::Result;
use crate::model_control::ModelAdmissionRequest;
use crate::store::Store;
use std::sync::OnceLock;
use uuid::Uuid;

pub struct TicketBudgetPorts {
    pub admit: fn(&Store, &ModelAdmissionRequest, Option<Uuid>) -> Result<()>,
}
static PORTS: OnceLock<TicketBudgetPorts> = OnceLock::new();

pub fn install(ports: TicketBudgetPorts) {
    let _ = PORTS.set(ports);
}

pub(crate) fn admit(
    store: &Store,
    request: &ModelAdmissionRequest,
    parent: Option<Uuid>,
) -> Result<()> {
    PORTS
        .get()
        .map_or(Ok(()), |ports| (ports.admit)(store, request, parent))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose};

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn admission_is_ungated_until_a_ticket_budget_port_is_installed_8525() {
        let store = Store::open_in_memory().unwrap();
        let request = ModelAdmissionRequest {
            purpose: ModelInvocationPurpose::SessionLaunchFresh,
            provider: None,
            model: None,
            backend: None,
            explicit_endpoint: false,
            effort: None,
            trigger: "test".into(),
            owner: InvocationOwner::default(),
            dedup_key: None,
            request_fingerprint: None,
            parent_invocation_id: None,
            retry_of_invocation_id: None,
            expected_usage: None,
            baseline_input_tokens: 0,
            baseline_output_tokens: 0,
            baseline_cache_creation_tokens: 0,
            baseline_cache_read_tokens: 0,
            baseline_reasoning_tokens: 0,
            baseline_embedding_input_count: 0,
            baseline_wall_time_ms: 0,
        };
        assert!(PORTS.get().is_none());
        admit(&store, &request, None).unwrap();
    }
}
