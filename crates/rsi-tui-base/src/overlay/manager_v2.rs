//! Manager policy and state surface data (#4228 slice 4): sections, the
//! surface, the board, decision parsing, the launch catalog picker and the
//! policy editor state. `rsi::overlay::manager_v2` re-exports them and keeps
//! the daemon calls and key handlers.
pub mod board;
pub mod catalog;
pub mod decisions;
pub mod policy;

use rsi_common::{
    harness_manager::HarnessManagerConfigV1, harness_manager_v2::ManagerInspectSectionV2,
    types::Session,
};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerSection {
    Board,
    Decisions,
    Inbox,
    Inspect(ManagerInspectSectionV2),
    Policy,
}

pub struct ManagerSurface {
    pub project_id: Uuid,
    pub identity: String,
    pub section: ManagerSection,
    pub ledger: board::BoardState,
    pub policy: Option<policy::PolicyState>,
    pub config: HarnessManagerConfigV1,
}

impl ManagerSection {
    pub fn inspect_section(self) -> ManagerInspectSectionV2 {
        match self {
            Self::Board => ManagerInspectSectionV2::Overview,
            Self::Decisions => ManagerInspectSectionV2::Decisions,
            Self::Inbox => ManagerInspectSectionV2::Requests,
            Self::Inspect(s) => s,
            Self::Policy => ManagerInspectSectionV2::Overview,
        }
    }
}

pub fn session_name(session: &Session) -> String {
    session
        .title
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!session.query.trim().is_empty()).then_some(session.query.as_str()))
        .map(str::to_string)
        .unwrap_or_else(|| session.id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_and_policy_sections_inspect_the_overview() {
        assert_eq!(
            ManagerSection::Board.inspect_section(),
            ManagerInspectSectionV2::Overview
        );
        assert_eq!(
            ManagerSection::Decisions.inspect_section(),
            ManagerInspectSectionV2::Decisions
        );
    }
}
