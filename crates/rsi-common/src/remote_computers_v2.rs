use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const METHOD_LIST_TODOS: &str = "RemoteListOperatorTodosV2";
pub const METHOD_LIST_COMPUTERS: &str = "RemoteListComputersV2";
pub const TODO_PAGE_LIMIT: u32 = 50;
pub const COMPUTERS_PAGE_LIMIT: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerStateV2 {
    Ok,
    Unreachable,
    Stale,
    Quarantined,
    PollingOff,
    Unsupported,
}

impl ComputerStateV2 {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Unreachable => "unreachable",
            Self::Stale => "stale",
            Self::Quarantined => "quarantined",
            Self::PollingOff => "polling_off",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerKindV2 {
    Hub,
    Satellite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerFeatureV2 {
    Todos,
    Issues,
    Projects,
    Messages,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputerV2 {
    pub computer: String,
    pub label: String,
    pub kind: ComputerKindV2,
    pub state: ComputerStateV2,
    pub last_seen_at: Option<String>,
    pub build_sha: Option<String>,
    pub features: Vec<ComputerFeatureV2>,
    pub messages_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputersResponseV2 {
    pub observed_at: String,
    pub computers: Vec<ComputerV2>,
    pub computers_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListSatelliteComputersRequestV2 {
    pub peer_ids: Vec<crate::satellite::SatelliteUuidV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteComputersResponseV2 {
    pub satellites: Vec<ComputerV2>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputerObservationV2 {
    pub computer: String,
    pub label: String,
    pub state: ComputerStateV2,
    pub observed_at: String,
    pub cached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputerResponseV2<T> {
    pub computer: ComputerObservationV2,
    pub data: Option<T>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatusFilterV2 {
    Open,
    Done,
    Dismissed,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatusV2 {
    Open,
    Done,
    Dismissed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoActorV2 {
    Operator,
    Manager,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoV2 {
    pub todo_id: Uuid,
    pub title: String,
    pub how: String,
    pub runnable: bool,
    pub priority: u8,
    pub status: TodoStatusV2,
    pub project_id: Option<Uuid>,
    pub project_name: Option<String>,
    pub issue: Option<u64>,
    pub session_id: Option<Uuid>,
    pub url: Option<String>,
    pub added_by: TodoActorV2,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub closed_by: Option<TodoActorV2>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodosResponseV2 {
    pub items: Vec<TodoV2>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub open_total: u32,
    pub scan_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_open_totals: Option<Vec<TodoProjectTotalV2>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoProjectTotalV2 {
    pub project_id: Uuid,
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListOperatorTodosRequestV2 {
    pub project_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_totals: bool,
    pub status: TodoStatusFilterV2,
    pub project: Option<String>,
    pub priorities: Vec<u8>,
    pub created_after: Option<String>,
    pub created_before: Option<String>,
    pub cursor: Option<String>,
    pub limit: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_and_feature_wire_values_are_closed() {
        assert_eq!(
            serde_json::to_string(&ComputerStateV2::PollingOff).unwrap(),
            "\"polling_off\""
        );
        assert_eq!(
            serde_json::to_string(&ComputerFeatureV2::Todos).unwrap(),
            "\"todos\""
        );
        assert!(serde_json::from_str::<ComputerStateV2>("\"unknown\"").is_err());
    }
}
