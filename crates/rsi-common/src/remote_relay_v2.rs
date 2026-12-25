use crate::{
    issue_workspace::{IssueBoardColumnV1, IssueBoardFiltersV1, IssueWorkspaceSortV1},
    remote_computers_v2::{ComputerResponseV2, TodoStatusFilterV2, TodosResponseV2},
    remote_issues_v2::{IssueBoardResponseV2, IssueDetailResponseV2, IssueListResponseV2},
    remote_manager_v2::{ConversationResponseV2, ListManagerSeatsResponseV2},
    remote_read::{HistoryResponseV1, SessionResponseV1, SessionsResponseV1},
    satellite::SatelliteUuidV1,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const METHOD_RELAY_READ: &str = "RemoteRelayReadV2";
pub const MAX_RELAY_REPLY_BYTES: usize = 1024 * 1024;
pub const MAX_RELAY_CURSOR_BYTES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayReadRequestV2 {
    pub peer_id: SatelliteUuidV1,
    pub call: RelayReadCallV2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RelayReadCallV2 {
    ListProjects {},
    ListManagerSeats {},
    ManagerConversation {
        project_id: Uuid,
        seat_session_id: Uuid,
        before: Option<String>,
    },
    ListSessions {
        project_id: Uuid,
        cursor: Option<String>,
    },
    GetSession {
        project_id: Uuid,
        session_id: Uuid,
    },
    HistoryPage {
        project_id: Uuid,
        session_id: Uuid,
        before: Option<String>,
    },
    ListTodos {
        status: TodoStatusFilterV2,
        project: Option<String>,
        priorities: Vec<u8>,
        created_after: Option<String>,
        created_before: Option<String>,
        cursor: Option<String>,
    },
    ListIssues {
        project_id: Uuid,
        filters: IssueBoardFiltersV1,
        sort: IssueWorkspaceSortV1,
        archived: bool,
        cursor: Option<String>,
        limit: u16,
    },
    IssueBoard {
        project_id: Uuid,
        filters: IssueBoardFiltersV1,
        column: Option<IssueBoardColumnV1>,
        done_hours: u32,
        cursor: Option<String>,
        limit: u32,
    },
    IssueDetail {
        project_id: Uuid,
        number: i64,
        handoffs_before: Option<i64>,
    },
}

impl RelayReadCallV2 {
    pub const fn project(&self) -> Option<Uuid> {
        match self {
            Self::ListProjects {} | Self::ListManagerSeats {} | Self::ListTodos { .. } => None,
            Self::ManagerConversation { project_id, .. }
            | Self::ListSessions { project_id, .. }
            | Self::GetSession { project_id, .. }
            | Self::HistoryPage { project_id, .. }
            | Self::ListIssues { project_id, .. }
            | Self::IssueBoard { project_id, .. }
            | Self::IssueDetail { project_id, .. } => Some(*project_id),
        }
    }

    pub const fn method(&self) -> &'static str {
        match self {
            Self::ListProjects {} => "ListProjects",
            Self::ListManagerSeats {} => "RemoteListManagerSeatsV2",
            Self::ManagerConversation { .. } => "RemoteGetManagerConversationV2",
            Self::ListSessions { .. } => "RemoteListSessionsV1",
            Self::GetSession { .. } => "RemoteGetSessionV1",
            Self::HistoryPage { .. } => "RemoteGetHistoryPageV1",
            Self::ListTodos { .. } => "RemoteListOperatorTodosV2",
            Self::ListIssues { .. } => "RemoteListIssuesV2",
            Self::IssueBoard { .. } => "RemoteGetIssueBoardV2",
            Self::IssueDetail { .. } => "RemoteGetIssueV2",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayProjectV2 {
    pub id: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayProjectInventoryV2 {
    pub projects: Vec<RelayProjectV2>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "body",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RelayReadDataV2 {
    ProjectInventory(RelayProjectInventoryV2),
    ManagerSeats(ListManagerSeatsResponseV2),
    Conversation(ConversationResponseV2),
    Sessions(SessionsResponseV1),
    Session(SessionResponseV1),
    History(HistoryResponseV1),
    Todos(TodosResponseV2),
    Issues(IssueListResponseV2),
    IssueBoard(IssueBoardResponseV2),
    IssueDetail(IssueDetailResponseV2),
}

pub type RelayReadResponseV2 = ComputerResponseV2<RelayReadDataV2>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn relay_request_is_closed_and_scope_is_not_supplied_by_the_caller() {
        let peer = Uuid::new_v4();
        for call in [
            json!({"kind":"list_manager_seats","project_ids":[]}),
            json!({"kind":"delete_session"}),
            json!({"kind":"list_projects","method":"GetConfig"}),
            json!({"kind":"list_sessions","project_id":peer,"project_ids":[]}),
        ] {
            assert!(
                serde_json::from_value::<RelayReadRequestV2>(json!({
                    "peer_id":peer,"call":&call
                }))
                .is_err(),
                "accepted invalid call {call}"
            );
        }
        let valid: RelayReadRequestV2 = serde_json::from_value(json!({
            "peer_id":peer,"call":{"kind":"list_manager_seats"}
        }))
        .unwrap();
        assert_eq!(valid.call.method(), "RemoteListManagerSeatsV2");
        let injection = json!({"peer_id":peer,"call":{"kind":"list_todos","status":"open","project":null,"priorities":[],"created_after":null,"created_before":null,"cursor":null,"project_ids":[peer]}});
        assert!(serde_json::from_value::<RelayReadRequestV2>(injection).is_err());
    }
}
