//! #5435 (#5431 I1): initiatives, the planning layer over Issues. Wire types of
//! the operator RPCs (`CreateInitiative`, `UpdateInitiative`, `GetInitiative`,
//! `ListInitiatives`, `LinkInitiativeIssue`, `PostInitiativeUpdate`) and of the
//! manager agent verbs (`AgentListInitiatives`, `AgentPostInitiativeUpdate`,
//! `AgentLinkInitiativeIssue`). Decisions:
//! `thoughts/shared/plans/2026-10-29-initiatives-i1-data-model.md`.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Nesting limit in levels; a root initiative is level 1.
pub const INITIATIVE_MAX_DEPTH: u32 = 5;
/// Default days between health updates.
pub const INITIATIVE_DEFAULT_CADENCE_DAYS: u32 = 7;
/// Largest update cadence in days.
pub const INITIATIVE_MAX_CADENCE_DAYS: u32 = 90;
/// Most initiatives one list returns, oldest first (`truncated` past it).
pub const INITIATIVE_LIST_LIMIT: usize = 500;
/// Most directly linked Issues one detail read returns.
pub const INITIATIVE_ISSUES_LIMIT: usize = 200;
/// Most initiatives (the root included) one rollup walks; past it the rollup
/// is `truncated` and its counts are lower bounds (#5466).
pub const INITIATIVE_ROLLUP_INITIATIVES_LIMIT: usize = 100;
/// Most live Issue links one rollup visits; past it the rollup is `truncated`.
pub const INITIATIVE_ROLLUP_LINKS_LIMIT: usize = 500;
/// The window of [`InitiativeRollup::landings_recent`], in days.
pub const INITIATIVE_RECENT_LANDING_DAYS: i64 = 7;
/// Default and largest number of updates one detail read returns.
pub const INITIATIVE_UPDATES_DEFAULT: u32 = 20;
pub const INITIATIVE_UPDATES_MAX: u32 = 100;
pub const INITIATIVE_TITLE_MAX_BYTES: usize = 512;
pub const INITIATIVE_STRATEGY_MAX_BYTES: usize = 65_536;
pub const INITIATIVE_UPDATE_BODY_MAX_BYTES: usize = 16_384;
pub const INITIATIVE_KEY_MAX_BYTES: usize = 128;

/// Refusal: params that do not decode or break a bound.
pub const INITIATIVE_INVALID_REQUEST: &str = "initiative_invalid_request";
/// Refusal: no such initiative (or not in the caller's project).
pub const INITIATIVE_NOT_FOUND: &str = "initiative_not_found";
/// Refusal: no such Issue (or not in the initiative's project).
pub const INITIATIVE_ISSUE_NOT_FOUND: &str = "initiative_issue_not_found";
/// Refusal: the new parent is the initiative itself or one of its descendants.
pub const INITIATIVE_PARENT_CYCLE: &str = "initiative_parent_cycle";
/// Refusal: the tree would be deeper than [`INITIATIVE_MAX_DEPTH`] levels.
pub const INITIATIVE_DEPTH_EXCEEDED: &str = "initiative_depth_exceeded";
/// Refusal: `expected_row_version` is not the current version.
pub const INITIATIVE_STALE_VERSION: &str = "initiative_stale_version";
/// Refusal: the idempotency key was used with different content.
pub const INITIATIVE_IDEMPOTENCY_CONFLICT: &str = "initiative_idempotency_conflict";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InitiativeStatus {
    Planned,
    Active,
    Completed,
    Cancelled,
}

impl InitiativeStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "Planned",
            Self::Active => "Active",
            Self::Completed => "Completed",
            Self::Cancelled => "Cancelled",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::Planned,
            Self::Active,
            Self::Completed,
            Self::Cancelled,
        ]
        .into_iter()
        .find(|status| status.as_str() == value)
    }

    /// Planned and Active initiatives owe health updates on their cadence.
    #[must_use]
    pub const fn expects_updates(self) -> bool {
        matches!(self, Self::Planned | Self::Active)
    }
}

/// Who owns the initiative: the operator, or the project's appointed manager
/// seat (whoever holds it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitiativeOwner {
    Operator,
    ProjectManager,
}

impl InitiativeOwner {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::ProjectManager => "project_manager",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Operator, Self::ProjectManager]
            .into_iter()
            .find(|owner| owner.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitiativeHealth {
    OnTrack,
    AtRisk,
    OffTrack,
}

impl InitiativeHealth {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnTrack => "on_track",
            Self::AtRisk => "at_risk",
            Self::OffTrack => "off_track",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::OnTrack, Self::AtRisk, Self::OffTrack]
            .into_iter()
            .find(|health| health.as_str() == value)
    }
}

/// The author of a health update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InitiativeAuthor {
    Operator,
    Session { session_id: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Initiative {
    pub id: Uuid,
    pub project_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub title: String,
    /// Why, and what success looks like.
    pub strategy: String,
    pub owner: InitiativeOwner,
    pub target_date: Option<NaiveDate>,
    pub status: InitiativeStatus,
    pub update_cadence_days: u32,
    pub row_version: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Progress over the initiative and all its descendants.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeRollup {
    /// Linked, unarchived Issues.
    pub issues_total: u32,
    pub issues_open: u32,
    pub issues_in_progress: u32,
    pub issues_closed: u32,
    pub issues_cancelled: u32,
    /// Merge-queue publications that name one of those Issues.
    pub landings: u32,
    /// The part of `landings` published in the last
    /// [`INITIATIVE_RECENT_LANDING_DAYS`] days (#5436: "landed this week").
    #[serde(default)]
    pub landings_recent: u32,
    pub last_landed_at: Option<DateTime<Utc>>,
    /// The walk stopped at [`INITIATIVE_ROLLUP_INITIATIVES_LIMIT`] or
    /// [`INITIATIVE_ROLLUP_LINKS_LIMIT`]: the counts are lower bounds.
    #[serde(default)]
    pub truncated: bool,
}

/// One initiative with its derived health, update due date and rollup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeSummary {
    pub initiative: Initiative,
    /// Nesting level, 1 for a root.
    pub depth: u32,
    /// The newest update's health; `None` before the first update.
    pub health: Option<InitiativeHealth>,
    pub last_update_at: Option<DateTime<Utc>>,
    /// When the next update is due; `None` unless Planned or Active.
    pub update_due_at: Option<DateTime<Utc>>,
    pub update_overdue: bool,
    pub rollup: InitiativeRollup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeUpdate {
    pub id: Uuid,
    pub initiative_id: Uuid,
    pub health: InitiativeHealth,
    pub body: String,
    pub author: InitiativeAuthor,
    pub created_at: DateTime<Utc>,
}

/// An Issue linked directly to the initiative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeIssueRef {
    pub display_number: u32,
    pub title: String,
    pub status: crate::types::IssueStatus,
    pub linked_at: DateTime<Utc>,
}

/// `GetInitiative` and `AgentListInitiatives {initiative_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeDetail {
    pub summary: InitiativeSummary,
    /// Direct children, oldest first.
    pub children: Vec<Uuid>,
    /// Directly linked Issues in link order (at most [`INITIATIVE_ISSUES_LIMIT`]).
    pub issues: Vec<InitiativeIssueRef>,
    pub issues_truncated: bool,
    /// Newest first.
    pub updates: Vec<InitiativeUpdate>,
}

fn text_ok(text: &str, min: usize, max: usize) -> bool {
    (min == 0 || !text.trim().is_empty())
        && text.len() >= min
        && text.len() <= max
        && !text.contains('\0')
}

fn key_ok(key: &str) -> bool {
    text_ok(key, 1, INITIATIVE_KEY_MAX_BYTES)
}

fn cadence_ok(days: Option<u32>) -> bool {
    days.is_none_or(|days| (1..=INITIATIVE_MAX_CADENCE_DAYS).contains(&days))
}

fn id_ok(id: Option<Uuid>) -> bool {
    id.is_none_or(|id| !id.is_nil())
}

/// Decode RPC params.
///
/// # Errors
/// [`INITIATIVE_INVALID_REQUEST`] for params that do not decode.
pub fn decode<T: serde::de::DeserializeOwned>(
    value: &serde_json::Value,
) -> Result<T, &'static str> {
    let value = if value.is_null() {
        serde_json::json!({})
    } else {
        value.clone()
    };
    serde_json::from_value(value).map_err(|_| INITIATIVE_INVALID_REQUEST)
}

/// `CreateInitiative` (operator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateInitiativeParams {
    pub project_id: Uuid,
    #[serde(default)]
    pub parent_id: Option<Uuid>,
    pub title: String,
    #[serde(default)]
    pub strategy: String,
    #[serde(default = "default_owner")]
    pub owner: InitiativeOwner,
    #[serde(default)]
    pub target_date: Option<NaiveDate>,
    #[serde(default = "default_status")]
    pub status: InitiativeStatus,
    #[serde(default)]
    pub update_cadence_days: Option<u32>,
    pub idempotency_key: String,
}

const fn default_owner() -> InitiativeOwner {
    InitiativeOwner::Operator
}

const fn default_status() -> InitiativeStatus {
    InitiativeStatus::Planned
}

impl CreateInitiativeParams {
    /// # Errors
    /// [`INITIATIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.project_id.is_nil()
            && id_ok(self.parent_id)
            && text_ok(&self.title, 1, INITIATIVE_TITLE_MAX_BYTES)
            && text_ok(&self.strategy, 0, INITIATIVE_STRATEGY_MAX_BYTES)
            && cadence_ok(self.update_cadence_days)
            && key_ok(&self.idempotency_key)
        {
            Ok(())
        } else {
            Err(INITIATIVE_INVALID_REQUEST)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateInitiativeResult {
    pub initiative: Initiative,
    /// A replay under the same idempotency key.
    pub deduplicated: bool,
}

// #8668: the appointed manager creates initiatives in its own project; the deciding session is recorded.
pub const INITIATIVE_CREATE_MANAGER_ONLY: &str = "initiative_create_manager_only";
pub const INITIATIVE_CREATE_OWN_PROJECT_ONLY: &str = "initiative_create_own_project_only";
pub const INITIATIVE_PROVENANCE_PREFIX: &str = "initiative_provenance:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCreateInitiativeRequestV1 {
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub parent_initiative_id: Option<Uuid>,
    pub title: String,
    #[serde(default)]
    pub strategy: String,
    #[serde(default)]
    pub target_date: Option<NaiveDate>,
    #[serde(default = "default_status")]
    pub status: InitiativeStatus,
    #[serde(default)]
    pub update_cadence_days: Option<u32>,
    pub idempotency_key: String,
}

impl AgentCreateInitiativeRequestV1 {
    /// # Errors
    /// [`INITIATIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if id_ok(self.project_id)
            && id_ok(self.parent_initiative_id)
            && text_ok(&self.title, 1, INITIATIVE_TITLE_MAX_BYTES)
            && text_ok(&self.strategy, 0, INITIATIVE_STRATEGY_MAX_BYTES)
            && cadence_ok(self.update_cadence_days)
            && key_ok(&self.idempotency_key)
        {
            Ok(())
        } else {
            Err(INITIATIVE_INVALID_REQUEST)
        }
    }

    #[must_use]
    pub fn into_params(self, project_id: Uuid) -> CreateInitiativeParams {
        CreateInitiativeParams {
            project_id,
            parent_id: self.parent_initiative_id,
            title: self.title,
            strategy: self.strategy,
            owner: InitiativeOwner::ProjectManager,
            target_date: self.target_date,
            status: self.status,
            update_cadence_days: self.update_cadence_days,
            idempotency_key: self.idempotency_key,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeProvenanceV1 {
    pub session_id: Uuid,
    pub at: String,
}

impl InitiativeProvenanceV1 {
    #[must_use]
    pub fn settings_key(initiative_id: Uuid) -> String {
        format!("{INITIATIVE_PROVENANCE_PREFIX}{initiative_id}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCreateInitiativeResultV1 {
    pub initiative: Initiative,
    pub deduplicated: bool,
    pub created_by_session_id: Option<Uuid>,
}

/// `UpdateInitiative` (operator): CAS on `expected_row_version`; every field
/// left out keeps its value. `parent_id` re-parents (depth and cycles are
/// checked); `clear_parent` makes the initiative a root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateInitiativeParams {
    pub initiative_id: Uuid,
    pub expected_row_version: i64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub strategy: Option<String>,
    #[serde(default)]
    pub owner: Option<InitiativeOwner>,
    #[serde(default)]
    pub target_date: Option<NaiveDate>,
    #[serde(default)]
    pub clear_target_date: bool,
    #[serde(default)]
    pub status: Option<InitiativeStatus>,
    #[serde(default)]
    pub update_cadence_days: Option<u32>,
    #[serde(default)]
    pub parent_id: Option<Uuid>,
    #[serde(default)]
    pub clear_parent: bool,
}

impl UpdateInitiativeParams {
    /// # Errors
    /// [`INITIATIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.initiative_id.is_nil()
            && self.expected_row_version >= 1
            && id_ok(self.parent_id)
            && self
                .title
                .as_deref()
                .is_none_or(|t| text_ok(t, 1, INITIATIVE_TITLE_MAX_BYTES))
            && self
                .strategy
                .as_deref()
                .is_none_or(|s| text_ok(s, 0, INITIATIVE_STRATEGY_MAX_BYTES))
            && cadence_ok(self.update_cadence_days)
            && !(self.clear_target_date && self.target_date.is_some())
            && !(self.clear_parent && self.parent_id.is_some())
        {
            Ok(())
        } else {
            Err(INITIATIVE_INVALID_REQUEST)
        }
    }
}

/// `GetInitiative` (operator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetInitiativeParams {
    pub initiative_id: Uuid,
    /// Newest updates to return, 0..=100; default 20.
    #[serde(default)]
    pub updates_limit: Option<u32>,
}

fn updates_limit_ok(limit: Option<u32>) -> bool {
    limit.is_none_or(|limit| limit <= INITIATIVE_UPDATES_MAX)
}

impl GetInitiativeParams {
    /// # Errors
    /// [`INITIATIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.initiative_id.is_nil() && updates_limit_ok(self.updates_limit) {
            Ok(())
        } else {
            Err(INITIATIVE_INVALID_REQUEST)
        }
    }
}

/// `ListInitiatives` (operator): every initiative of a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListInitiativesParams {
    pub project_id: Uuid,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListInitiativesResult {
    /// Roots first, then by creation; children name their `parent_id`.
    pub initiatives: Vec<InitiativeSummary>,
    pub truncated: bool,
}

/// `LinkInitiativeIssue` and `AgentLinkInitiativeIssue`: put Issue
/// `display_number` under `initiative_id` (moving it from any other), or clear
/// its initiative when `initiative_id` is omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkInitiativeIssueParams {
    pub display_number: u32,
    #[serde(default)]
    pub initiative_id: Option<Uuid>,
}

pub type AgentLinkInitiativeIssueRequestV1 = LinkInitiativeIssueParams;

impl LinkInitiativeIssueParams {
    /// # Errors
    /// [`INITIATIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.display_number >= 1 && id_ok(self.initiative_id) {
            Ok(())
        } else {
            Err(INITIATIVE_INVALID_REQUEST)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkInitiativeIssueResult {
    pub display_number: u32,
    pub initiative_id: Option<Uuid>,
    pub previous_initiative_id: Option<Uuid>,
    /// False when the Issue already had that initiative.
    pub changed: bool,
}

/// `PostInitiativeUpdate` and `AgentPostInitiativeUpdate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostInitiativeUpdateParams {
    pub initiative_id: Uuid,
    pub health: InitiativeHealth,
    pub body: String,
    pub idempotency_key: String,
}

pub type AgentPostInitiativeUpdateRequestV1 = PostInitiativeUpdateParams;

impl PostInitiativeUpdateParams {
    /// # Errors
    /// [`INITIATIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.initiative_id.is_nil()
            && text_ok(&self.body, 1, INITIATIVE_UPDATE_BODY_MAX_BYTES)
            && key_ok(&self.idempotency_key)
        {
            Ok(())
        } else {
            Err(INITIATIVE_INVALID_REQUEST)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostInitiativeUpdateResult {
    pub update: InitiativeUpdate,
    pub deduplicated: bool,
}

/// `AgentListInitiatives {project_id?, initiative_id?, updates_limit?}`: the
/// project's initiatives, or one initiative's detail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentListInitiativesRequestV1 {
    /// Global manager only: a granted project; default the caller's own.
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub initiative_id: Option<Uuid>,
    #[serde(default)]
    pub updates_limit: Option<u32>,
}

impl AgentListInitiativesRequestV1 {
    /// # Errors
    /// [`INITIATIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if id_ok(self.project_id)
            && id_ok(self.initiative_id)
            && updates_limit_ok(self.updates_limit)
            && (self.initiative_id.is_some() || self.updates_limit.is_none())
        {
            Ok(())
        } else {
            Err(INITIATIVE_INVALID_REQUEST)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListInitiativesResultV1 {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initiatives: Vec<InitiativeSummary>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<InitiativeDetail>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_create_request_fixes_the_owner_and_bounds_its_fields() {
        let request: AgentCreateInitiativeRequestV1 = decode(&serde_json::json!({
            "title": "Grow", "idempotency_key": "k"
        }))
        .unwrap();
        assert_eq!(request.validate(), Ok(()));
        let project = Uuid::new_v4();
        let params = request.clone().into_params(project);
        assert_eq!(params.project_id, project);
        assert_eq!(params.owner, InitiativeOwner::ProjectManager);
        assert_eq!(params.validate(), Ok(()));
        let blank = AgentCreateInitiativeRequestV1 {
            title: " ".into(),
            ..request
        };
        assert_eq!(blank.validate(), Err(INITIATIVE_INVALID_REQUEST));
        assert_eq!(
            decode::<AgentCreateInitiativeRequestV1>(&serde_json::json!({
                "title": "t", "idempotency_key": "k", "owner": "operator"
            })),
            Err(INITIATIVE_INVALID_REQUEST)
        );
    }

    #[test]
    fn requests_validate_their_bounds() {
        let create: CreateInitiativeParams = decode(&serde_json::json!({
            "project_id": Uuid::new_v4(), "title": "Grow", "idempotency_key": "k"
        }))
        .unwrap();
        assert_eq!(create.owner, InitiativeOwner::Operator);
        assert_eq!(create.status, InitiativeStatus::Planned);
        assert_eq!(create.validate(), Ok(()));
        let blank = CreateInitiativeParams {
            title: "  ".into(),
            ..create.clone()
        };
        assert_eq!(blank.validate(), Err(INITIATIVE_INVALID_REQUEST));
        let cadence = CreateInitiativeParams {
            update_cadence_days: Some(91),
            ..create
        };
        assert_eq!(cadence.validate(), Err(INITIATIVE_INVALID_REQUEST));
        let both = UpdateInitiativeParams {
            initiative_id: Uuid::new_v4(),
            expected_row_version: 1,
            parent_id: Some(Uuid::new_v4()),
            clear_parent: true,
            ..UpdateInitiativeParams::default()
        };
        assert_eq!(both.validate(), Err(INITIATIVE_INVALID_REQUEST));
        assert_eq!(
            decode::<PostInitiativeUpdateParams>(&serde_json::json!({
                "initiative_id": Uuid::new_v4(), "health": "sideways", "body": "b",
                "idempotency_key": "k"
            })),
            Err(INITIATIVE_INVALID_REQUEST)
        );
        let list = AgentListInitiativesRequestV1 {
            updates_limit: Some(5),
            ..AgentListInitiativesRequestV1::default()
        };
        assert_eq!(list.validate(), Err(INITIATIVE_INVALID_REQUEST));
    }

    #[test]
    fn enums_round_trip_their_stored_strings() {
        for status in [
            InitiativeStatus::Planned,
            InitiativeStatus::Active,
            InitiativeStatus::Completed,
            InitiativeStatus::Cancelled,
        ] {
            assert_eq!(InitiativeStatus::parse(status.as_str()), Some(status));
            assert_eq!(
                serde_json::to_value(status).unwrap(),
                serde_json::json!(status.as_str())
            );
        }
        for health in [
            InitiativeHealth::OnTrack,
            InitiativeHealth::AtRisk,
            InitiativeHealth::OffTrack,
        ] {
            assert_eq!(InitiativeHealth::parse(health.as_str()), Some(health));
            assert_eq!(
                serde_json::to_value(health).unwrap(),
                serde_json::json!(health.as_str())
            );
        }
        for owner in [InitiativeOwner::Operator, InitiativeOwner::ProjectManager] {
            assert_eq!(InitiativeOwner::parse(owner.as_str()), Some(owner));
            assert_eq!(
                serde_json::to_value(owner).unwrap(),
                serde_json::json!(owner.as_str())
            );
        }
    }
}
