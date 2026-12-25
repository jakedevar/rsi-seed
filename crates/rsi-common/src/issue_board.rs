//! #5430 K1 (#5432): the operator Issue board contract.
//!
//! A board shows a project's Issues in columns derived from daemon state, never
//! hand-maintained: Backlog and Ready (Open, unblocked, the operator's stage),
//! Blocked (open blockers), In progress (a live Issue-bound worker), Verifying
//! (that worker's newest job is a running `scoped_test`), Landing (a live merge
//! queue entry) and Done (Closed inside a recent window). Within a column cards
//! order by a lexicographic fractional rank, so a reorder writes one row.

use super::{OperatorIssueMutationResultV1, validate_mutation_identity, validate_project_id};
use crate::types::IssueStatus;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const ISSUE_BOARD_DEFAULT_LIMIT: u32 = 50;
pub const ISSUE_BOARD_MAX_LIMIT: u32 = 200;
pub const ISSUE_BOARD_DEFAULT_DONE_WINDOW_HOURS: u32 = 7 * 24;
pub const ISSUE_BOARD_MAX_DONE_WINDOW_HOURS: u32 = 90 * 24;
/// Longest stored rank (the `issue_board_positions.rank` CHECK).
pub const ISSUE_BOARD_RANK_MAX_BYTES: usize = 255;

/// Bus event type of the push that says a project's board may have changed
/// (#6311). The payload is [`IssueBoardChangedEventV1`]; a subscriber re-reads
/// `GetIssueBoard` and never reads the change from the event.
pub const ISSUE_BOARD_CHANGED_EVENT: &str = "issue_board_changed";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardChangedEventV1 {
    pub project_id: Uuid,
}
/// Rank digits in ascending byte order (base 36).
const RANK_DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueBoardColumnV1 {
    Backlog,
    Ready,
    Blocked,
    InProgress,
    Verifying,
    Landing,
    Done,
}

impl IssueBoardColumnV1 {
    /// Board order, left to right.
    pub const ALL: [Self; 7] = [
        Self::Backlog,
        Self::Ready,
        Self::Blocked,
        Self::InProgress,
        Self::Verifying,
        Self::Landing,
        Self::Done,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Ready => "ready",
            Self::Blocked => "blocked",
            Self::InProgress => "in_progress",
            Self::Verifying => "verifying",
            Self::Landing => "landing",
            Self::Done => "done",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|column| column.as_str() == value)
            .ok_or_else(|| format!("unknown Issue board column {value:?}"))
    }

    /// Columns that carry live pipeline work for the card.
    #[must_use]
    pub const fn is_live_pipeline(self) -> bool {
        matches!(self, Self::InProgress | Self::Verifying | Self::Landing)
    }
}

/// The operator's Backlog/Ready choice for an Open, unblocked card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueBoardStageV1 {
    Backlog,
    Ready,
}

impl IssueBoardStageV1 {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Ready => "ready",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "backlog" => Ok(Self::Backlog),
            "ready" => Ok(Self::Ready),
            other => Err(format!("unknown Issue board stage {other:?}")),
        }
    }
}

/// Where a MoveIssue puts a card: a board column or `cancelled` (the card
/// leaves the board).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueBoardMoveTargetV1 {
    Backlog,
    Ready,
    Blocked,
    InProgress,
    Verifying,
    Landing,
    Done,
    Cancelled,
}

impl IssueBoardMoveTargetV1 {
    #[must_use]
    pub const fn column(self) -> Option<IssueBoardColumnV1> {
        match self {
            Self::Backlog => Some(IssueBoardColumnV1::Backlog),
            Self::Ready => Some(IssueBoardColumnV1::Ready),
            Self::Blocked => Some(IssueBoardColumnV1::Blocked),
            Self::InProgress => Some(IssueBoardColumnV1::InProgress),
            Self::Verifying => Some(IssueBoardColumnV1::Verifying),
            Self::Landing => Some(IssueBoardColumnV1::Landing),
            Self::Done => Some(IssueBoardColumnV1::Done),
            Self::Cancelled => None,
        }
    }
}

/// Keyset position inside one column: the last card's effective rank and
/// display number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueBoardCursorV1 {
    pub rank: String,
    pub display_number: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetIssueBoardRequestV1 {
    pub project_id: Uuid,
    /// Read one column only (required with `after`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<IssueBoardColumnV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<IssueBoardCursorV1>,
    /// Cards per column, 1..=200 (default 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// How far back Done reaches, 1..=2160 hours (default 168).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_window_hours: Option<u32>,
    /// #5437: only the Issues live-linked to this initiative or one of its
    /// sub-initiatives (totals and cursors count the filtered cards).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiative_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<IssueBoardFiltersV1>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueBoardFiltersV1 {
    #[serde(default)]
    pub statuses: Vec<IssueStatus>,
    #[serde(default)]
    pub priorities: Vec<u8>,
    #[serde(default)]
    pub labels_any: Vec<String>,
    #[serde(default)]
    pub query: Option<String>,
}

impl GetIssueBoardRequestV1 {
    pub fn validate(&self) -> Result<(), String> {
        validate_project_id(self.project_id)?;
        if let Some(filters) = &self.filters {
            let request = crate::issue_workspace::ListIssuesPageRequestV1 {
                project_id: self.project_id,
                statuses: filters.statuses.clone(),
                priorities: filters.priorities.clone(),
                readiness: Default::default(),
                assignee: None,
                unassigned: false,
                labels_all: vec![],
                labels_any: filters.labels_any.clone(),
                provenance: vec![],
                query: filters.query.clone(),
                archive: Default::default(),
                sort: Default::default(),
                direction: Default::default(),
                cursor: None,
                limit: 1,
                initiative_id: None,
            };
            request.validate()?;
        }
        if self.after.is_some() && self.column.is_none() {
            return Err("after requires column".to_string());
        }
        if let Some(after) = &self.after {
            validate_issue_board_rank(&after.rank)?;
            if after.display_number < 1 {
                return Err("after.display_number must be positive".to_string());
            }
        }
        if self
            .limit
            .is_some_and(|limit| !(1..=ISSUE_BOARD_MAX_LIMIT).contains(&limit))
        {
            return Err(format!("limit must be 1..={ISSUE_BOARD_MAX_LIMIT}"));
        }
        if self
            .done_window_hours
            .is_some_and(|hours| !(1..=ISSUE_BOARD_MAX_DONE_WINDOW_HOURS).contains(&hours))
        {
            return Err(format!(
                "done_window_hours must be 1..={ISSUE_BOARD_MAX_DONE_WINDOW_HOURS}"
            ));
        }
        Ok(())
    }

    #[must_use]
    pub fn effective_limit(&self) -> u32 {
        self.limit.unwrap_or(ISSUE_BOARD_DEFAULT_LIMIT)
    }

    #[must_use]
    pub fn effective_done_window_hours(&self) -> u32 {
        self.done_window_hours
            .unwrap_or(ISSUE_BOARD_DEFAULT_DONE_WINDOW_HOURS)
    }

    /// The keyset cursor as the board statement binds it: (rank, display number).
    #[must_use]
    pub fn cursor(&self) -> Option<(&str, i64)> {
        self.after
            .as_ref()
            .map(|after| (after.rank.as_str(), after.display_number))
    }
}

/// The latest Issue-bound worker of a card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardWorkerV1 {
    pub session_id: Uuid,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub status: String,
}

/// The newest job of that worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardJobV1 {
    pub job_id: Uuid,
    pub kind: String,
    pub state: String,
    pub scoped_test: bool,
}

/// The newest live merge-queue entry for the card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardQueueEntryV1 {
    pub entry_id: Uuid,
    pub state: String,
    pub sequence: i64,
}

/// What live work other than an Issue-bound worker holds a card (#7211).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueBoardLiveSourceKindV1 {
    /// A live topology execution (`issue-pipeline*`) whose input names the Issue.
    Pipeline,
    /// The Issue's assignee is `satellite:<label> ...`, the satellite hold.
    Satellite,
}

/// The live work behind a card that has no Issue-bound worker launch: the
/// newest live topology execution naming the Issue, else a satellite hold.
/// `label` is the operator text, for example `pipeline 8d6b6355 · implement`
/// or `satellite arch-laptop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardLiveSourceV1 {
    pub kind: IssueBoardLiveSourceKindV1,
    pub label: String,
    /// The execution (pipeline only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<Uuid>,
    /// The execution's newest live node (pipeline only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The satellite label (satellite only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub satellite: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardCardV1 {
    #[serde(default)]
    pub project_id: Uuid,
    pub issue_id: Uuid,
    pub display_number: i64,
    pub title: String,
    pub status: IssueStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u8>,
    pub labels: Vec<String>,
    pub row_version: i64,
    pub column: IssueBoardColumnV1,
    /// Effective rank: the stored one, or the default (priority, number).
    pub rank: String,
    pub rank_explicit: bool,
    pub stage: IssueBoardStageV1,
    pub stage_explicit: bool,
    pub open_blockers: u32,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<IssueBoardWorkerV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<IssueBoardJobV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<IssueBoardQueueEntryV1>,
    /// #7211: the live topology execution or satellite hold behind the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<IssueBoardLiveSourceV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardColumnPageV1 {
    pub column: IssueBoardColumnV1,
    /// Cards in the column, whatever the page holds.
    pub total: u64,
    pub cards: Vec<IssueBoardCardV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<IssueBoardCursorV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardV1 {
    pub project_id: Uuid,
    pub generated_at: DateTime<Utc>,
    pub limit: u32,
    pub done_window_hours: u32,
    /// Every column in board order, or the one requested.
    pub columns: Vec<IssueBoardColumnPageV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveIssueRequestV1 {
    pub project_id: Uuid,
    pub issue_id: Uuid,
    pub expected_row_version: i64,
    pub idempotency_key: String,
    pub to: IssueBoardMoveTargetV1,
    /// The card that ends up directly above the moved one (absent: top).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_issue_id: Option<Uuid>,
    /// The card that ends up directly below it (absent: bottom).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_issue_id: Option<Uuid>,
}

impl MoveIssueRequestV1 {
    /// The Issues a move reads from the board: the card and its neighbours.
    #[must_use]
    pub fn board_issue_ids(&self) -> [Option<Uuid>; 3] {
        [
            Some(self.issue_id),
            self.after_issue_id,
            self.before_issue_id,
        ]
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_mutation_identity(
            self.project_id,
            self.issue_id,
            self.expected_row_version,
            &self.idempotency_key,
        )?;
        for neighbour in [self.after_issue_id, self.before_issue_id]
            .into_iter()
            .flatten()
        {
            if neighbour.is_nil() || neighbour == self.issue_id {
                return Err("a neighbour must be another, non-nil Issue".to_string());
            }
        }
        if self.after_issue_id.is_some() && self.after_issue_id == self.before_issue_id {
            return Err("after_issue_id and before_issue_id must differ".to_string());
        }
        if self.to == IssueBoardMoveTargetV1::Cancelled
            && (self.after_issue_id.is_some() || self.before_issue_id.is_some())
        {
            return Err("a move to cancelled takes no neighbours".to_string());
        }
        Ok(())
    }
}

/// The board facts a move recorded, carried on its Issue event
/// (`request.board_move`). The request fields decide replay; `from_column`,
/// `rank` and `stage` record what the move wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueBoardMoveSemanticV1 {
    pub to: IssueBoardMoveTargetV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_issue_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_issue_id: Option<Uuid>,
    pub from_column: IssueBoardColumnV1,
    /// The card's effective rank and stage after the move.
    pub rank: String,
    pub stage: IssueBoardStageV1,
}

impl IssueBoardMoveSemanticV1 {
    pub fn validate(&self) -> Result<(), String> {
        validate_issue_board_rank(&self.rank)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveIssueResultV1 {
    #[serde(flatten)]
    pub mutation: OperatorIssueMutationResultV1,
    pub from_column: IssueBoardColumnV1,
    pub to: IssueBoardMoveTargetV1,
    /// The card's effective rank after the move.
    pub rank: String,
    pub stage: IssueBoardStageV1,
}

/// Why a MoveIssue was refused (message `issue_board_move_refused`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueBoardMoveRefusalCodeV1 {
    /// The target column is derived from live state (Blocked, In progress,
    /// Verifying, Landing); a card cannot be placed there by hand.
    DerivedColumn,
    /// The card has live pipeline work (a worker, a gating test or a queue
    /// entry); a stage or status move would contradict it.
    LivePipelineState,
    /// The card has open blockers, so it is Blocked whatever its stage.
    BlockedByOpenDependency,
    /// The card is Closed or Cancelled; reopen it with a status update.
    IssueClosed,
    IssueArchived,
    /// A named neighbour is not in the target column of this project.
    NeighbourNotInColumn,
    /// `after_issue_id` does not rank above `before_issue_id`.
    NeighbourOrderInvalid,
    /// No rank fits between the neighbours within the rank length bound.
    RankExhausted,
    /// The move changes nothing.
    NoChange,
}

impl IssueBoardMoveRefusalCodeV1 {
    #[must_use]
    pub const fn next_action(self) -> &'static str {
        match self {
            Self::DerivedColumn => {
                "cards enter that column only as live daemon state changes; move within it or to backlog, ready, done or cancelled"
            }
            Self::LivePipelineState => {
                "wait for the worker, job or queue entry to settle, or change the Issue status directly"
            }
            Self::BlockedByOpenDependency => "close or remove the open blockers first",
            Self::IssueClosed => "reopen the Issue with UpdateIssueStatusV2 first",
            Self::IssueArchived => "restore the Issue first",
            Self::NeighbourNotInColumn => "refresh the board and name cards of the target column",
            Self::NeighbourOrderInvalid => "refresh the board; after must rank above before",
            Self::RankExhausted => "place the card next to other neighbours",
            Self::NoChange => "choose another column or position",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardMoveRefusalV1 {
    pub code: IssueBoardMoveRefusalCodeV1,
    pub issue_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_column: Option<IssueBoardColumnV1>,
    pub to: IssueBoardMoveTargetV1,
    /// Names the live state or rule the move contradicts.
    pub reason: String,
    pub next_action: String,
}

impl IssueBoardMoveRefusalV1 {
    #[must_use]
    pub fn new(
        code: IssueBoardMoveRefusalCodeV1,
        request: &MoveIssueRequestV1,
        from_column: Option<IssueBoardColumnV1>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            code,
            issue_id: request.issue_id,
            from_column,
            to: request.to,
            reason: reason.into(),
            next_action: code.next_action().to_string(),
        }
    }
}

impl MoveIssueResultV1 {
    #[must_use]
    pub fn recorded(
        mutation: OperatorIssueMutationResultV1,
        board: IssueBoardMoveSemanticV1,
    ) -> Self {
        Self {
            mutation,
            from_column: board.from_column,
            to: board.to,
            rank: board.rank,
            stage: board.stage,
        }
    }
}

impl IssueBoardV1 {
    /// Group classified cards (each with its column total, in rank order, at
    /// most `limit + 1` per column) into the requested column pages.
    #[must_use]
    pub fn from_cards(
        request: &GetIssueBoardRequestV1,
        generated_at: DateTime<Utc>,
        cards: impl IntoIterator<Item = (IssueBoardCardV1, u64)>,
    ) -> Self {
        let limit = request.effective_limit();
        let columns = request
            .column
            .map_or_else(|| IssueBoardColumnV1::ALL.to_vec(), |column| vec![column]);
        let mut pages: Vec<IssueBoardColumnPageV1> = columns
            .into_iter()
            .map(|column| IssueBoardColumnPageV1 {
                column,
                total: 0,
                cards: Vec::new(),
                next_cursor: None,
            })
            .collect();
        for (card, total) in cards {
            let Some(page) = pages.iter_mut().find(|page| page.column == card.column) else {
                continue;
            };
            page.total = total;
            if page.cards.len() < limit as usize {
                page.cards.push(card);
            } else if let Some(last) = page.cards.last() {
                page.next_cursor = Some(IssueBoardCursorV1 {
                    rank: last.rank.clone(),
                    display_number: last.display_number,
                });
            }
        }
        Self {
            project_id: request.project_id,
            generated_at,
            limit,
            done_window_hours: request.effective_done_window_hours(),
            columns: pages,
        }
    }
}

/// What an admitted move writes: a status (Done, Cancelled), a position row
/// (`rank` and/or `stage`, when set) and the event record `semantic`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueBoardMovePlanV1 {
    pub status: Option<IssueStatus>,
    pub rank: Option<String>,
    pub stage: Option<IssueBoardStageV1>,
    pub semantic: IssueBoardMoveSemanticV1,
}

/// Names the live work that holds a card in its column.
fn live_reason(card: &IssueBoardCardV1) -> String {
    match (card.column, &card.queue, &card.job, &card.worker) {
        (IssueBoardColumnV1::Landing, Some(queue), _, _) => {
            format!("merge queue entry {} is {}", queue.entry_id, queue.state)
        }
        (IssueBoardColumnV1::Verifying, _, Some(job), _) => {
            format!("scoped_test job {} is {}", job.job_id, job.state)
        }
        (_, _, _, Some(worker)) => {
            format!("bound worker {} is {}", worker.session_id, worker.status)
        }
        (column, ..) => match &card.source {
            Some(source) => format!("{} is live", source.label),
            None => format!("the card is {}", column.as_str()),
        },
    }
}

/// Decide a move against the live board. `cards` holds the moved card and
/// the named neighbours as the board classifies them now (a card absent from
/// it is off the board: Cancelled, or Closed outside the Done window).
pub fn plan_issue_board_move(
    request: &MoveIssueRequestV1,
    cards: &[IssueBoardCardV1],
) -> Result<IssueBoardMovePlanV1, IssueBoardMoveRefusalV1> {
    use IssueBoardMoveRefusalCodeV1 as Code;
    use IssueBoardMoveTargetV1 as To;
    let find = |id: Uuid| cards.iter().find(|card| card.issue_id == id);
    let Some(card) = find(request.issue_id) else {
        return Err(IssueBoardMoveRefusalV1::new(
            Code::IssueClosed,
            request,
            None,
            "the Issue is off the board (Cancelled, or Closed outside the Done window)",
        ));
    };
    let from = card.column;
    let refuse =
        |code, reason: String| IssueBoardMoveRefusalV1::new(code, request, Some(from), reason);
    let to_column = request.to.column();
    let has_neighbours = request.after_issue_id.is_some() || request.before_issue_id.is_some();
    let (mut status, mut stage) = (None, None);
    if to_column == Some(from) {
        if !has_neighbours {
            return Err(refuse(
                Code::NoChange,
                format!("the card is already in {}", from.as_str()),
            ));
        }
    } else {
        match request.to {
            To::Blocked | To::InProgress | To::Verifying | To::Landing => {
                let target = to_column.map_or("", IssueBoardColumnV1::as_str);
                return Err(refuse(
                    Code::DerivedColumn,
                    format!("{target} is derived from live daemon state"),
                ));
            }
            _ if from == IssueBoardColumnV1::Done => {
                return Err(refuse(Code::IssueClosed, "the Issue is Closed".to_string()));
            }
            _ if from.is_live_pipeline() => {
                return Err(refuse(Code::LivePipelineState, live_reason(card)));
            }
            To::Backlog | To::Ready if from == IssueBoardColumnV1::Blocked => {
                let reason = format!("{} open blocker(s)", card.open_blockers);
                return Err(refuse(Code::BlockedByOpenDependency, reason));
            }
            To::Backlog => stage = Some(IssueBoardStageV1::Backlog),
            To::Ready => stage = Some(IssueBoardStageV1::Ready),
            To::Done => status = Some(IssueStatus::Closed),
            To::Cancelled => status = Some(IssueStatus::Cancelled),
        }
    }
    let mut rank = None;
    if has_neighbours {
        let target = to_column.unwrap_or(from);
        let neighbour = |id: Option<Uuid>| match id.map(|id| (id, find(id))) {
            None => Ok(None),
            Some((_, Some(other))) if other.column == target => Ok(Some(other.rank.as_str())),
            Some((id, _)) => Err(refuse(
                Code::NeighbourNotInColumn,
                format!("Issue {id} is not in {}", target.as_str()),
            )),
        };
        let (low, high) = (
            neighbour(request.after_issue_id)?,
            neighbour(request.before_issue_id)?,
        );
        if let (Some(low), Some(high)) = (low, high)
            && low >= high
        {
            let reason = format!("after rank {low} does not sort before before rank {high}");
            return Err(refuse(Code::NeighbourOrderInvalid, reason));
        }
        match issue_board_rank_between(low, high) {
            Ok(between) => rank = Some(between),
            Err(_) => {
                let reason = "no rank fits between the neighbours".to_string();
                return Err(refuse(Code::RankExhausted, reason));
            }
        }
    }
    let semantic = IssueBoardMoveSemanticV1 {
        to: request.to,
        after_issue_id: request.after_issue_id,
        before_issue_id: request.before_issue_id,
        from_column: from,
        rank: rank.clone().unwrap_or_else(|| card.rank.clone()),
        stage: stage.unwrap_or(card.stage),
    };
    Ok(IssueBoardMovePlanV1 {
        status,
        rank,
        stage,
        semantic,
    })
}

fn rank_digit(byte: u8) -> Option<usize> {
    RANK_DIGITS.iter().position(|digit| *digit == byte)
}

/// A stored or cursor rank: 1..=255 bytes of `[0-9a-z]`, never ending in `0`
/// (so a rank always fits between any two distinct ranks).
pub fn validate_issue_board_rank(rank: &str) -> Result<(), String> {
    if rank.is_empty()
        || rank.len() > ISSUE_BOARD_RANK_MAX_BYTES
        || rank.bytes().any(|byte| rank_digit(byte).is_none())
        || rank.ends_with('0')
    {
        return Err(format!(
            "Issue board rank must be 1..={ISSUE_BOARD_RANK_MAX_BYTES} bytes of [0-9a-z] not ending in 0"
        ));
    }
    Ok(())
}

/// The rank of a card the operator never moved: priority (none sorts as 5),
/// then display number. Keep in step with `DEFAULT_RANK_SQL` in the store.
#[must_use]
pub fn default_issue_board_rank(priority: Option<u8>, display_number: i64) -> String {
    format!("m{}{display_number:010}i", priority.unwrap_or(5))
}

/// A rank strictly between `low` and `high` (`None` is an open end). Both
/// bounds must be valid ranks with `low < high`. The result is valid; `Err`
/// names an invalid bound or a result past the length bound.
pub fn issue_board_rank_between(low: Option<&str>, high: Option<&str>) -> Result<String, String> {
    for rank in [low, high].into_iter().flatten() {
        validate_issue_board_rank(rank)?;
    }
    if let (Some(low), Some(high)) = (low, high)
        && low >= high
    {
        return Err("low rank must sort before high rank".to_string());
    }
    let bytes = rank_midpoint(low.unwrap_or("").as_bytes(), high.map(str::as_bytes));
    let rank = String::from_utf8(bytes).map_err(|error| error.to_string())?;
    validate_issue_board_rank(&rank).map_err(|_| "rank_exhausted".to_string())?;
    Ok(rank)
}

/// Midpoint of two base-36 fractions `0.low` and `0.high` (`None` = 1.0).
/// Requires `low < high`, neither ending in `0`; the result ends in a nonzero
/// digit and sorts strictly between them.
fn rank_midpoint(low: &[u8], high: Option<&[u8]>) -> Vec<u8> {
    if let Some(high) = high {
        let mut shared = 0;
        while shared < high.len() && low.get(shared).copied().unwrap_or(b'0') == high[shared] {
            shared += 1;
        }
        if shared > 0 {
            let mut out = high[..shared].to_vec();
            let rest = low.get(shared..).unwrap_or(&[]);
            out.extend(rank_midpoint(rest, Some(&high[shared..])));
            return out;
        }
    }
    let low_digit = low.first().and_then(|byte| rank_digit(*byte)).unwrap_or(0);
    let high_digit = high
        .and_then(|high| high.first())
        .and_then(|byte| rank_digit(*byte))
        .unwrap_or(RANK_DIGITS.len());
    if high_digit - low_digit > 1 {
        return vec![RANK_DIGITS[(low_digit + high_digit).div_ceil(2)]];
    }
    if let Some(high) = high
        && high.len() > 1
    {
        return vec![high[0]];
    }
    let mut out = vec![RANK_DIGITS[low_digit]];
    out.extend(rank_midpoint(low.get(1..).unwrap_or(&[]), None));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn between(low: Option<&str>, high: Option<&str>) -> String {
        let rank = issue_board_rank_between(low, high).unwrap();
        if let Some(low) = low {
            assert!(low < rank.as_str(), "{low} < {rank}");
        }
        if let Some(high) = high {
            assert!(rank.as_str() < high, "{rank} < {high}");
        }
        rank
    }

    #[test]
    fn rank_between_sorts_strictly_inside_its_bounds() {
        assert_eq!(between(None, None), "i");
        between(Some("a"), Some("b"));
        between(Some("a"), Some("a1"));
        between(Some("0001"), Some("0002"));
        between(None, Some("1"));
        between(None, Some("01"));
        between(Some("z"), None);
        between(Some("zzzz"), None);
        let low = default_issue_board_rank(Some(2), 7);
        let high = default_issue_board_rank(Some(2), 8);
        between(Some(&low), Some(&high));
        assert!(default_issue_board_rank(Some(1), 900) < default_issue_board_rank(Some(2), 1));
        assert!(default_issue_board_rank(Some(4), 900) < default_issue_board_rank(None, 1));
        validate_issue_board_rank(&default_issue_board_rank(None, 1)).unwrap();
    }

    #[test]
    fn repeated_inserts_at_one_spot_stay_ordered_and_bounded() {
        // Always insert directly after the head and directly before the tail:
        // the two worst cases for growth.
        let mut ranks = vec![between(None, None)];
        for step in 0..400 {
            if step % 2 == 0 {
                let rank = between(Some(&ranks[0]), ranks.get(1).map(String::as_str));
                ranks.insert(1, rank);
            } else {
                let rank = between(None, Some(&ranks[0]));
                ranks.insert(0, rank);
            }
            assert!(ranks.windows(2).all(|pair| pair[0] < pair[1]));
        }
        assert!(ranks.iter().all(|rank| rank.len() < 120), "{ranks:?}");
    }

    #[test]
    fn invalid_ranks_and_bounds_are_refused() {
        for rank in ["", "a0", "A", "a-b"] {
            assert!(validate_issue_board_rank(rank).is_err(), "{rank:?}");
        }
        assert!(issue_board_rank_between(Some("b"), Some("a")).is_err());
        assert!(issue_board_rank_between(Some("b"), Some("b")).is_err());
        let longest = "z".repeat(ISSUE_BOARD_RANK_MAX_BYTES);
        assert_eq!(
            issue_board_rank_between(Some(&longest), None).unwrap_err(),
            "rank_exhausted"
        );
    }

    #[test]
    fn move_request_validation_names_bad_neighbours() {
        let issue = Uuid::new_v4();
        let request = MoveIssueRequestV1 {
            project_id: Uuid::new_v4(),
            issue_id: issue,
            expected_row_version: 1,
            idempotency_key: "k".to_string(),
            to: IssueBoardMoveTargetV1::Ready,
            after_issue_id: Some(issue),
            before_issue_id: None,
        };
        assert!(request.validate().is_err());
        let request = MoveIssueRequestV1 {
            after_issue_id: None,
            ..request
        };
        request.validate().unwrap();
        let board = GetIssueBoardRequestV1 {
            project_id: Uuid::new_v4(),
            column: None,
            after: Some(IssueBoardCursorV1 {
                rank: "i".to_string(),
                display_number: 1,
            }),
            limit: None,
            done_window_hours: None,
            initiative_id: None,
            filters: None,
        };
        assert_eq!(board.validate().unwrap_err(), "after requires column");
    }
}
