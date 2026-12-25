use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const SATELLITE_PLACEMENT_MANAGER_ONLY: &str = "satellite_placement_manager_only";
pub const SATELLITE_PLACEMENT_OWN_PROJECT_ONLY: &str = "satellite_placement_own_project_only";
pub const SATELLITE_PLACEMENT_VETO_OPERATOR_ONLY: &str = "satellite_placement_veto_operator_only";
pub const SATELLITE_PLACEMENT_UNKNOWN_PEER: &str = "satellite_placement_unknown_peer";
pub const SATELLITE_PLACEMENT_VETOED: &str = "satellite_placement_vetoed";
pub const SATELLITE_PLACEMENT_PEERS_OPERATOR_ONLY: &str = "satellite_placement_peers_operator_only";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SatellitePlacedRunV1 {
    pub project_id: Uuid,
    pub issue_number: Option<i64>,
    pub execution_id: Uuid,
    pub peer_id: Uuid,
    pub peer_label: String,
    pub node_id: Option<String>,
    pub state: String,
    pub source_commit: Option<String>,
    pub queue_entry_id: Option<Uuid>,
    pub outcome: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SatellitePlacementCountsV1 {
    pub peer_id: Uuid,
    pub peer_label: String,
    pub placed: u64,
    pub running: u64,
    pub landed: u64,
    pub failed: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SatellitePlacementSwitchV1 {
    pub peer_id: Uuid,
    pub peer_label: String,
    pub enabled: bool,
    pub vetoed: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SatellitePeerPlacementV1 {
    pub vetoed: bool,
    pub enabled_projects: Vec<Uuid>,
    pub runs: Vec<SatellitePlacedRunV1>,
    #[serde(default)]
    pub runs_truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_placed_run_keeps_its_wire_names_and_a_bare_peer_readout_is_off_8646() {
        let off = SatellitePeerPlacementV1::default();
        assert!(!off.vetoed && off.enabled_projects.is_empty() && off.runs.is_empty());
        let run = SatellitePlacedRunV1 {
            project_id: Uuid::from_u128(1),
            issue_number: Some(8646),
            execution_id: Uuid::from_u128(2),
            peer_id: Uuid::from_u128(3),
            peer_label: "laptop".into(),
            node_id: Some("land".into()),
            state: "succeeded".into(),
            source_commit: Some("abcdef0123456789abcdef0123456789abcdef01".into()),
            queue_entry_id: Some(Uuid::from_u128(4)),
            outcome: Some("published".into()),
            updated_at: DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        };
        let wire = serde_json::to_value(&run).unwrap();
        for (field, expected) in [
            ("peer_label", "laptop"),
            ("node_id", "land"),
            ("state", "succeeded"),
            ("source_commit", "abcdef0123456789abcdef0123456789abcdef01"),
            ("queue_entry_id", "00000000-0000-0000-0000-000000000004"),
            ("outcome", "published"),
        ] {
            assert_eq!(wire[field], expected, "{field}");
        }
        assert_eq!(
            serde_json::from_value::<SatellitePlacedRunV1>(wire).unwrap(),
            run
        );
    }
}
