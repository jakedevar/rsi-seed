use crate::issue_workspace::{
    IssueBoardColumnV1, IssueBoardFiltersV1, IssueWorkspaceReadinessV1, IssueWorkspaceSortV1,
};
use crate::types::IssueStatus;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const METHOD_LIST_ISSUES: &str = "RemoteListIssuesV2";
pub const METHOD_ISSUE_BOARD: &str = "RemoteGetIssueBoardV2";
pub const METHOD_GET_ISSUE: &str = "RemoteGetIssueV2";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueListRequestV2 {
    pub project_ids: Vec<Uuid>,
    pub project_id: Uuid,
    pub filters: IssueBoardFiltersV1,
    pub sort: IssueWorkspaceSortV1,
    pub archived: bool,
    pub cursor: Option<String>,
    pub limit: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueBoardRequestV2 {
    pub project_ids: Vec<Uuid>,
    pub project_id: Uuid,
    pub filters: IssueBoardFiltersV1,
    pub column: Option<IssueBoardColumnV1>,
    pub done_hours: u32,
    pub cursor: Option<String>,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueDetailRequestV2 {
    pub project_ids: Vec<Uuid>,
    pub project_id: Uuid,
    pub number: i64,
    pub handoffs_before: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueRowV2 {
    pub project_id: Uuid,
    pub issue_id: Uuid,
    pub number: i64,
    pub title: String,
    pub status: IssueStatus,
    pub priority: Option<u8>,
    pub labels: Vec<String>,
    pub assignee: Option<String>,
    pub readiness: IssueWorkspaceReadinessV1,
    pub open_blockers: u32,
    pub dependents: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueListResponseV2 {
    pub rows: Vec<IssueRowV2>,
    pub next_cursor: Option<String>,
    pub previous_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<IssueTextProvenanceV2>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueWorkerV2 {
    pub provider: String,
    pub model: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueCardV2 {
    pub project_id: Uuid,
    pub issue_id: Uuid,
    pub number: i64,
    pub title: String,
    pub status: IssueStatus,
    pub priority: Option<u8>,
    pub labels: Vec<String>,
    pub open_blockers: u32,
    pub updated_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    pub worker: Option<IssueWorkerV2>,
    pub verifying: bool,
    pub landing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueColumnV2 {
    pub column: IssueBoardColumnV1,
    pub total: u64,
    pub cards: Vec<IssueCardV2>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueBoardResponseV2 {
    pub columns: Vec<IssueColumnV2>,
    pub generated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<IssueTextProvenanceV2>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueDetailV2 {
    pub project_id: Uuid,
    pub issue_id: Uuid,
    pub number: i64,
    pub title: String,
    pub status: IssueStatus,
    pub priority: Option<u8>,
    pub labels: Vec<String>,
    pub assignee: Option<String>,
    pub readiness: IssueWorkspaceReadinessV1,
    pub open_blockers: u32,
    pub dependents: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    pub body: String,
    pub body_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueHandoffV2 {
    pub sequence: i64,
    pub author: String,
    pub created_at: DateTime<Utc>,
    pub body: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueDetailResponseV2 {
    pub issue: IssueDetailV2,
    pub handoffs: Vec<IssueHandoffV2>,
    pub handoffs_total: i64,
    pub older_handoffs_before: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<IssueTextProvenanceV2>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueTextProvenanceV2 {
    UntrustedSatellite,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_board_request_round_trips_and_rejects_unknown_fields() {
        let project = Uuid::new_v4();
        let request = IssueBoardRequestV2 {
            project_ids: vec![project],
            project_id: project,
            filters: Default::default(),
            column: Some(IssueBoardColumnV1::Ready),
            done_hours: 168,
            cursor: None,
            limit: 25,
        };
        let mut wire = serde_json::to_value(&request).unwrap();
        let decoded: IssueBoardRequestV2 = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded.project_id, project);
        assert_eq!(decoded.column, Some(IssueBoardColumnV1::Ready));
        wire["unexpected"] = serde_json::json!(true);
        assert!(serde_json::from_value::<IssueBoardRequestV2>(wire).is_err());
    }
}
