//! Finite ticket launch policy (#5689). One USD is one million micro USD.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Immutable policy carried by the launch journal, including reviews and resumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TicketBudget {
    pub issue_id: Uuid,
    pub limit_micro_usd: u64,
}

pub const EXHAUSTED: &str = "ticket_budget_exhausted";
pub const COST_UNKNOWN: &str = "ticket_budget_cost_unknown";
pub const BOUNDARY_UNSUPPORTED: &str = "ticket_budget_boundary_unsupported";
pub const POLICY_CONFLICT: &str = "ticket_budget_policy_conflict";
pub const STOP_CODES: [&str; 3] = [EXHAUSTED, COST_UNKNOWN, BOUNDARY_UNSUPPORTED];

// Format: `AgentTopologyExecute` inputs.ticket_budget_micro_usd, with inputs.issue.
pub const LIMIT_INPUT_KEY: &str = "ticket_budget_micro_usd";
// Format: the run's stored inputs.ticket_budget = {"issue_id":"<uuid>","limit_micro_usd":<u64>}.
pub const RECORD_INPUT_KEY: &str = "ticket_budget";

impl TicketBudget {
    #[must_use]
    pub fn limit_usd(&self) -> f64 {
        self.limit_micro_usd as f64 / 1_000_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control_schema::AgentControlVerbV1;
    use serde_json::json;

    #[test]
    fn the_stored_record_counts_micro_usd_and_accepts_no_other_field() {
        let budget = TicketBudget {
            issue_id: Uuid::nil(),
            limit_micro_usd: 1_500_000,
        };
        assert!((budget.limit_usd() - 1.5).abs() < 1e-12);
        let record = json!({"issue_id": Uuid::nil(), "limit_micro_usd": 1_500_000});
        assert_eq!(
            serde_json::to_value(&budget).ok(),
            Some(record.clone()),
            "{RECORD_INPUT_KEY}"
        );
        let mut widened = record;
        widened["currency"] = json!("EUR");
        assert!(serde_json::from_value::<TicketBudget>(widened).is_err());
    }

    #[test]
    fn the_execute_verb_tells_a_manager_how_to_set_a_budget() {
        let schema: serde_json::Value = serde_json::from_str(
            AgentControlVerbV1::TopologyExecute
                .descriptor()
                .parameters_json(),
        )
        .unwrap_or_default();
        let help = schema["properties"]["inputs"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(help.contains(LIMIT_INPUT_KEY), "{help}");
        assert!(help.contains("1000000 = USD 1"), "{help}");
        assert!(help.contains(POLICY_CONFLICT), "{help}");
    }
}
