//! #5433 (#5430 K2): the kanban board view of the Local Issues tab.
//!
//! Column membership and rank come only from the daemon's `GetIssueBoard`;
//! the board never classifies a card itself and never writes optimistically.
//! A move is one `MoveIssue` the daemon may refuse with a typed reason. The
//! navigation and move shaping below mirror the desktop board
//! (`desktop/src/issues-board-model.ts`), so the same key sends the same
//! request from both surfaces.

use rsi_common::issue_workspace::{
    IssueBoardCardV1, IssueBoardColumnPageV1, IssueBoardColumnV1, IssueBoardMoveRefusalV1,
    IssueBoardMoveTargetV1, IssueBoardV1, MoveIssueRequestV1,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Cards per column the board reads (the desktop board reads the same page).
pub const ISSUE_BOARD_TUI_LIMIT: u32 = 50;

/// How the Local tab shows its Issues. The table stays the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueLocalView {
    #[default]
    Table,
    Board,
}

/// The board cursor: a column and the card selected in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueBoardSelection {
    /// `None` is the first column (Backlog).
    #[serde(default)]
    pub column: Option<IssueBoardColumnV1>,
    #[serde(default)]
    pub issue_id: Option<Uuid>,
}

impl IssueBoardSelection {
    #[must_use]
    pub fn column(&self) -> IssueBoardColumnV1 {
        self.column.unwrap_or(IssueBoardColumnV1::Backlog)
    }
}

/// The last move outcome, shown on the board until the next move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueBoardNotice {
    pub text: String,
    pub error: bool,
}

/// A key that moves the selected card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueBoardCardMove {
    /// `H`: to the top of the column on the left.
    Left,
    /// `L`: to the top of the column on the right.
    Right,
    /// `K`: one place up in its column.
    Up,
    /// `J`: one place down in its column.
    Down,
    /// `D`: to the top of Done (closes the Issue).
    Done,
}

#[must_use]
pub const fn issue_board_column_title(column: IssueBoardColumnV1) -> &'static str {
    match column {
        IssueBoardColumnV1::Backlog => "Backlog",
        IssueBoardColumnV1::Ready => "Ready",
        IssueBoardColumnV1::Blocked => "Blocked",
        IssueBoardColumnV1::InProgress => "In progress",
        IssueBoardColumnV1::Verifying => "Verifying",
        IssueBoardColumnV1::Landing => "Landing",
        IssueBoardColumnV1::Done => "Done",
    }
}

#[must_use]
pub const fn issue_board_column_target(column: IssueBoardColumnV1) -> IssueBoardMoveTargetV1 {
    match column {
        IssueBoardColumnV1::Backlog => IssueBoardMoveTargetV1::Backlog,
        IssueBoardColumnV1::Ready => IssueBoardMoveTargetV1::Ready,
        IssueBoardColumnV1::Blocked => IssueBoardMoveTargetV1::Blocked,
        IssueBoardColumnV1::InProgress => IssueBoardMoveTargetV1::InProgress,
        IssueBoardColumnV1::Verifying => IssueBoardMoveTargetV1::Verifying,
        IssueBoardColumnV1::Landing => IssueBoardMoveTargetV1::Landing,
        IssueBoardColumnV1::Done => IssueBoardMoveTargetV1::Done,
    }
}

fn column_index(column: IssueBoardColumnV1) -> usize {
    IssueBoardColumnV1::ALL
        .iter()
        .position(|candidate| *candidate == column)
        .unwrap_or(0)
}

#[must_use]
pub fn issue_board_page(
    board: &IssueBoardV1,
    column: IssueBoardColumnV1,
) -> Option<&IssueBoardColumnPageV1> {
    board.columns.iter().find(|page| page.column == column)
}

#[must_use]
pub fn issue_board_card(board: &IssueBoardV1, issue_id: Uuid) -> Option<&IssueBoardCardV1> {
    board
        .columns
        .iter()
        .flat_map(|page| page.cards.iter())
        .find(|card| card.issue_id == issue_id)
}

fn page_cards(board: &IssueBoardV1, column: IssueBoardColumnV1) -> &[IssueBoardCardV1] {
    issue_board_page(board, column).map_or(&[], |page| page.cards.as_slice())
}

/// #6298: how the cards of each column are grouped. A lane only regroups what
/// a column shows; the daemon's rank order holds inside every lane, and a move
/// still names real neighbours of the column.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueBoardLane {
    /// One list per column (the default).
    #[default]
    None,
    /// P1 to P4, then Issues with no priority.
    Priority,
    /// The Issue's first label alphabetically, then Issues with no label.
    Label,
}

impl IssueBoardLane {
    /// `z`: the next lane mode.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::None => Self::Priority,
            Self::Priority => Self::Label,
            Self::Label => Self::None,
        }
    }

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Priority => "priority",
            Self::Label => "label",
        }
    }
}

/// The lane a card sits in: its sort key and the header text. Lanes with no
/// value sort last.
fn lane_of(lane: IssueBoardLane, card: &IssueBoardCardV1) -> (u8, String, String) {
    match lane {
        IssueBoardLane::None => (0, String::new(), String::new()),
        IssueBoardLane::Priority => match card.priority {
            Some(priority) => (priority, String::new(), format!("P{priority}")),
            None => (u8::MAX, String::new(), "No priority".to_string()),
        },
        IssueBoardLane::Label => match card.labels.iter().min() {
            Some(label) => (0, label.clone(), label.clone()),
            None => (1, String::new(), "No label".to_string()),
        },
    }
}

/// The header of the lane `card` sits in; `None` when lanes are off.
#[must_use]
pub fn issue_board_lane_header(lane: IssueBoardLane, card: &IssueBoardCardV1) -> Option<String> {
    (lane != IssueBoardLane::None).then(|| lane_of(lane, card).2)
}

/// A column's cards in the order they are shown: grouped by lane, rank order
/// kept inside each lane.
#[must_use]
pub fn issue_board_lane_cards(
    cards: &[IssueBoardCardV1],
    lane: IssueBoardLane,
) -> Vec<&IssueBoardCardV1> {
    let mut shown: Vec<&IssueBoardCardV1> = cards.iter().collect();
    shown.sort_by_cached_key(|card| {
        let (order, key, _) = lane_of(lane, card);
        (order, key)
    });
    shown
}

fn lane_page_cards(
    board: &IssueBoardV1,
    column: IssueBoardColumnV1,
    lane: IssueBoardLane,
) -> Vec<&IssueBoardCardV1> {
    issue_board_lane_cards(page_cards(board, column), lane)
}

/// The WIP limits `w` steps through; the step after the last is off.
pub const ISSUE_BOARD_WIP_STEPS: [u32; 4] = [3, 5, 8, 13];

/// The limit `w` sets after `current` (`None`: off).
#[must_use]
pub fn next_issue_board_wip(current: Option<u32>) -> Option<u32> {
    match current {
        None => Some(ISSUE_BOARD_WIP_STEPS[0]),
        Some(limit) => ISSUE_BOARD_WIP_STEPS
            .iter()
            .copied()
            .find(|step| *step > limit),
    }
}

/// A column is over its limit when it holds more cards than the limit; no
/// limit never is.
#[must_use]
pub fn issue_board_over_wip(limit: Option<u32>, total: u64) -> bool {
    limit.is_some_and(|limit| total > u64::from(limit))
}

/// The column title's count: `total`, or `total/limit` when a limit is set.
#[must_use]
pub fn issue_board_count_text(limit: Option<u32>, total: u64) -> String {
    match limit {
        Some(limit) if issue_board_over_wip(Some(limit), total) => {
            format!("{total}/{limit} OVER")
        }
        Some(limit) => format!("{total}/{limit}"),
        None => total.to_string(),
    }
}

/// Follow the selected card to whatever column the daemon now puts it in; a
/// card that left the board selects the first card of the current column.
#[must_use]
pub fn reconcile_issue_board_selection(
    board: &IssueBoardV1,
    selection: &IssueBoardSelection,
) -> IssueBoardSelection {
    if let Some(card) = selection
        .issue_id
        .and_then(|issue_id| issue_board_card(board, issue_id))
    {
        return IssueBoardSelection {
            column: Some(card.column),
            issue_id: Some(card.issue_id),
        };
    }
    // A cursor that never chose a column opens on the first card of the board.
    let column = selection.column.unwrap_or_else(|| {
        IssueBoardColumnV1::ALL
            .into_iter()
            .find(|column| !page_cards(board, *column).is_empty())
            .unwrap_or(IssueBoardColumnV1::Backlog)
    });
    IssueBoardSelection {
        column: Some(column),
        issue_id: page_cards(board, column).first().map(|card| card.issue_id),
    }
}

/// `h`/`l` (`dx`) and `j`/`k` (`dy`): move the cursor, keeping the row when
/// changing column and clamping at every edge.
#[must_use]
pub fn navigate_issue_board(
    board: &IssueBoardV1,
    selection: &IssueBoardSelection,
    dx: isize,
    dy: isize,
) -> IssueBoardSelection {
    navigate_issue_board_in_lane(board, selection, IssueBoardLane::None, dx, dy)
}

/// [`navigate_issue_board`] over the cards in the order `lane` shows them.
#[must_use]
pub fn navigate_issue_board_in_lane(
    board: &IssueBoardV1,
    selection: &IssueBoardSelection,
    lane: IssueBoardLane,
    dx: isize,
    dy: isize,
) -> IssueBoardSelection {
    let at = column_index(selection.column()) as isize;
    let last = IssueBoardColumnV1::ALL.len() as isize - 1;
    let column = IssueBoardColumnV1::ALL[(at + dx).clamp(0, last) as usize];
    let row = selection
        .issue_id
        .and_then(|issue_id| {
            lane_page_cards(board, selection.column(), lane)
                .iter()
                .position(|card| card.issue_id == issue_id)
        })
        .unwrap_or(0) as isize;
    let cards = lane_page_cards(board, column, lane);
    let issue_id = (!cards.is_empty())
        .then(|| cards[(row + dy).clamp(0, cards.len() as isize - 1) as usize].issue_id);
    IssueBoardSelection {
        column: Some(column),
        issue_id,
    }
}

/// Place `card` in `page`'s column directly above the visible card `before`
/// (`None`: at the column end). The neighbours come from the page as read;
/// no rank or row version is ever made up here.
pub fn issue_board_move_request(
    project_id: Uuid,
    card: &IssueBoardCardV1,
    page: &IssueBoardColumnPageV1,
    before: Option<Uuid>,
    idempotency_key: String,
) -> Result<MoveIssueRequestV1, String> {
    let others: Vec<&IssueBoardCardV1> = page
        .cards
        .iter()
        .filter(|other| other.issue_id != card.issue_id)
        .collect();
    let index = match before {
        None => others.len(),
        Some(before) => others
            .iter()
            .position(|other| other.issue_id == before)
            .ok_or_else(|| "The target card moved; refresh the board (r)".to_string())?,
    };
    if before.is_none() && page.next_cursor.is_some() {
        return Err(format!(
            "{} has more cards than the board shows; move the card above a visible one",
            issue_board_column_title(page.column)
        ));
    }
    Ok(MoveIssueRequestV1 {
        project_id,
        issue_id: card.issue_id,
        expected_row_version: card.row_version,
        idempotency_key,
        to: issue_board_column_target(page.column),
        after_issue_id: index
            .checked_sub(1)
            .and_then(|above| others.get(above))
            .map(|other| other.issue_id),
        before_issue_id: others.get(index).map(|other| other.issue_id),
    })
}

/// The `MoveIssue` a card-move key sends for the selected card. `Ok(None)`
/// means there is nothing to do (the card is already at that edge).
pub fn issue_board_key_move(
    project_id: Uuid,
    board: &IssueBoardV1,
    issue_id: Uuid,
    card_move: IssueBoardCardMove,
    idempotency_key: String,
) -> Result<Option<MoveIssueRequestV1>, String> {
    issue_board_key_move_in_lane(
        project_id,
        board,
        issue_id,
        card_move,
        IssueBoardLane::None,
        idempotency_key,
    )
}

/// [`issue_board_key_move`] with lanes on: `J`/`K` reorder among the card's
/// lane peers, and the request still names real column neighbours, so the
/// daemon's one rank per card stays one rank per card.
pub fn issue_board_key_move_in_lane(
    project_id: Uuid,
    board: &IssueBoardV1,
    issue_id: Uuid,
    card_move: IssueBoardCardMove,
    lane: IssueBoardLane,
    idempotency_key: String,
) -> Result<Option<MoveIssueRequestV1>, String> {
    let Some(card) = issue_board_card(board, issue_id) else {
        return Err("The selected card left the board; refresh the board (r)".to_string());
    };
    let at = column_index(card.column);
    let target = match card_move {
        IssueBoardCardMove::Left => at.checked_sub(1),
        IssueBoardCardMove::Right => Some(at + 1),
        IssueBoardCardMove::Done => Some(column_index(IssueBoardColumnV1::Done)),
        IssueBoardCardMove::Up | IssueBoardCardMove::Down => Some(at),
    };
    let Some(column) = target.and_then(|index| IssueBoardColumnV1::ALL.get(index).copied()) else {
        return Ok(None);
    };
    let Some(page) = issue_board_page(board, column) else {
        return Err(format!(
            "{} is not on the board; refresh the board (r)",
            issue_board_column_title(column)
        ));
    };
    let before = match card_move {
        IssueBoardCardMove::Left | IssueBoardCardMove::Right | IssueBoardCardMove::Done => {
            page.cards.first().map(|first| first.issue_id)
        }
        IssueBoardCardMove::Up | IssueBoardCardMove::Down => {
            let own_lane = lane_of(lane, card);
            let peers: Vec<&IssueBoardCardV1> = page
                .cards
                .iter()
                .filter(|other| lane_of(lane, other) == own_lane)
                .collect();
            let row = peers
                .iter()
                .position(|other| other.issue_id == issue_id)
                .unwrap_or(0);
            match card_move {
                IssueBoardCardMove::Up if row > 0 => Some(peers[row - 1].issue_id),
                // Directly after the next peer: the column card that follows it.
                IssueBoardCardMove::Down if row + 1 < peers.len() => {
                    let next = peers[row + 1].issue_id;
                    page.cards
                        .iter()
                        .position(|other| other.issue_id == next)
                        .and_then(|at| page.cards.get(at + 1))
                        .map(|other| other.issue_id)
                }
                _ => return Ok(None),
            }
        }
    };
    if card_move == IssueBoardCardMove::Done && card.column == IssueBoardColumnV1::Done {
        return Ok(None);
    }
    issue_board_move_request(project_id, card, page, before, idempotency_key).map(Some)
}

/// The live pipeline line of a card: pipeline or satellite source, worker,
/// newest job, queue entry and open blockers, in that order (the desktop
/// `pipelineText`).
#[must_use]
pub fn issue_board_pipeline_text(card: &IssueBoardCardV1) -> String {
    let mut parts = Vec::new();
    if let Some(source) = &card.source {
        parts.push(source.label.clone());
    }
    if let Some(worker) = &card.worker {
        let model = worker.model.as_deref().unwrap_or("");
        parts.push(format!("{} {model} · {}", worker.provider, worker.status));
    }
    if let Some(job) = &card.job {
        let kind = if job.scoped_test {
            "scoped_test"
        } else {
            job.kind.as_str()
        };
        parts.push(format!("{kind}: {}", job.state));
    }
    if let Some(queue) = &card.queue {
        parts.push(format!("Queue #{}: {}", queue.sequence, queue.state));
    }
    if card.open_blockers > 0 {
        parts.push(format!("{} open blockers", card.open_blockers));
    }
    parts.join(" · ")
}

/// The operator-facing text of a typed `issue_board_move_refused`.
#[must_use]
pub fn issue_board_refusal_text(refusal: &IssueBoardMoveRefusalV1) -> String {
    let code = serde_json::to_value(refusal.code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", refusal.code));
    format!(
        "Move refused ({code}): {} — {}",
        refusal.reason, refusal.next_action
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rsi_common::issue_workspace::{
        IssueBoardCursorV1, IssueBoardJobV1, IssueBoardMoveRefusalCodeV1, IssueBoardQueueEntryV1,
        IssueBoardStageV1, IssueBoardWorkerV1,
    };
    use rsi_common::types::IssueStatus;

    fn card(number: i64, column: IssueBoardColumnV1) -> IssueBoardCardV1 {
        IssueBoardCardV1 {
            project_id: Uuid::from_u128(1),
            issue_id: Uuid::from_u128(number as u128),
            display_number: number,
            title: format!("Issue {number}"),
            status: IssueStatus::Open,
            priority: Some(3),
            labels: Vec::new(),
            row_version: number + 100,
            column,
            rank: format!("m3{number:010}i"),
            rank_explicit: false,
            stage: IssueBoardStageV1::Backlog,
            stage_explicit: false,
            open_blockers: 0,
            updated_at: Utc::now(),
            closed_at: None,
            worker: None,
            job: None,
            queue: None,
            source: None,
        }
    }

    fn board(cards: Vec<IssueBoardCardV1>) -> IssueBoardV1 {
        IssueBoardV1 {
            project_id: Uuid::from_u128(9),
            generated_at: Utc::now(),
            limit: ISSUE_BOARD_TUI_LIMIT,
            done_window_hours: 168,
            columns: IssueBoardColumnV1::ALL
                .iter()
                .map(|column| {
                    let cards: Vec<_> = cards
                        .iter()
                        .filter(|card| card.column == *column)
                        .cloned()
                        .collect();
                    IssueBoardColumnPageV1 {
                        column: *column,
                        total: cards.len() as u64,
                        cards,
                        next_cursor: None,
                    }
                })
                .collect(),
        }
    }

    fn id(number: u128) -> Option<Uuid> {
        Some(Uuid::from_u128(number))
    }

    #[test]
    fn board_navigation_keeps_the_row_and_clamps_at_every_edge() {
        use IssueBoardColumnV1::{Backlog, Blocked, Done, Ready};
        let board = board(vec![
            card(1, Backlog),
            card(2, Backlog),
            card(3, Backlog),
            card(4, Ready),
            card(5, Ready),
            card(6, Done),
        ]);
        let start = IssueBoardSelection {
            column: Some(Backlog),
            issue_id: id(2),
        };
        let right = navigate_issue_board(&board, &start, 1, 0);
        assert_eq!(right.column, Some(Ready));
        assert_eq!(right.issue_id, id(5), "row 1 stays row 1");
        let down = navigate_issue_board(&board, &right, 0, 1);
        assert_eq!(down.issue_id, id(5), "clamped at the column end");
        let empty = navigate_issue_board(&board, &right, 1, 0);
        assert_eq!(empty.column, Some(Blocked));
        assert_eq!(empty.issue_id, None);
        let left_edge = navigate_issue_board(&board, &start, -1, -1);
        assert_eq!(left_edge.column, Some(Backlog));
        assert_eq!(left_edge.issue_id, id(1));
        let right_edge = navigate_issue_board(
            &board,
            &IssueBoardSelection {
                column: Some(Done),
                issue_id: id(6),
            },
            1,
            0,
        );
        assert_eq!(right_edge.column, Some(Done));
        assert_eq!(right_edge.issue_id, id(6));
    }

    /// Column mapping: the selected card follows the column the daemon
    /// derives for it, so a worker starting moves the cursor with the card.
    #[test]
    fn board_selection_follows_the_card_to_its_live_column() {
        use IssueBoardColumnV1::{InProgress, Ready, Verifying};
        let selection = IssueBoardSelection {
            column: Some(Ready),
            issue_id: id(7),
        };
        let mut started = card(7, InProgress);
        started.worker = Some(IssueBoardWorkerV1 {
            session_id: Uuid::from_u128(70),
            provider: "Claude".to_string(),
            model: Some("opus".to_string()),
            status: "Running".to_string(),
        });
        let followed = reconcile_issue_board_selection(&board(vec![started.clone()]), &selection);
        assert_eq!(followed.column, Some(InProgress));
        assert_eq!(followed.issue_id, id(7));
        let mut verifying = started;
        verifying.column = Verifying;
        let followed = reconcile_issue_board_selection(&board(vec![verifying]), &followed);
        assert_eq!(followed.column, Some(Verifying));
        let gone = reconcile_issue_board_selection(&board(vec![card(8, Verifying)]), &followed);
        assert_eq!(gone.column, Some(Verifying));
        assert_eq!(gone.issue_id, id(8));
    }

    #[test]
    fn a_fresh_cursor_opens_on_the_first_card_and_a_chosen_empty_column_stays() {
        use IssueBoardColumnV1::{Backlog, Ready};
        let board = board(vec![card(4, Ready)]);
        let fresh = reconcile_issue_board_selection(&board, &IssueBoardSelection::default());
        assert_eq!(fresh.column, Some(Ready));
        assert_eq!(fresh.issue_id, id(4));
        let chosen = IssueBoardSelection {
            column: Some(Backlog),
            issue_id: None,
        };
        let kept = reconcile_issue_board_selection(&board, &chosen);
        assert_eq!(kept.column, Some(Backlog));
        assert_eq!(kept.issue_id, None);
    }

    #[test]
    fn card_moves_name_the_neighbours_the_desktop_board_names() {
        use IssueBoardColumnV1::{Backlog, Done, Ready};
        let project = Uuid::from_u128(9);
        let board = board(vec![
            card(1, Backlog),
            card(2, Backlog),
            card(3, Backlog),
            card(4, Ready),
            card(6, Done),
        ]);
        let key = || "key".to_string();
        let right = issue_board_key_move(
            project,
            &board,
            Uuid::from_u128(2),
            IssueBoardCardMove::Right,
            key(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(right.to, IssueBoardMoveTargetV1::Ready);
        assert_eq!(right.after_issue_id, None);
        assert_eq!(right.before_issue_id, id(4));
        assert_eq!(right.expected_row_version, 102);
        let up = issue_board_key_move(
            project,
            &board,
            Uuid::from_u128(2),
            IssueBoardCardMove::Up,
            key(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(up.to, IssueBoardMoveTargetV1::Backlog);
        assert_eq!((up.after_issue_id, up.before_issue_id), (None, id(1)));
        let down = issue_board_key_move(
            project,
            &board,
            Uuid::from_u128(2),
            IssueBoardCardMove::Down,
            key(),
        )
        .unwrap()
        .unwrap();
        assert_eq!((down.after_issue_id, down.before_issue_id), (id(3), None));
        let done = issue_board_key_move(
            project,
            &board,
            Uuid::from_u128(1),
            IssueBoardCardMove::Done,
            key(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(done.to, IssueBoardMoveTargetV1::Done);
        assert_eq!(done.before_issue_id, id(6));
        for (issue, card_move) in [
            (1, IssueBoardCardMove::Left),
            (1, IssueBoardCardMove::Up),
            (3, IssueBoardCardMove::Down),
            (6, IssueBoardCardMove::Right),
            (6, IssueBoardCardMove::Done),
        ] {
            assert_eq!(
                issue_board_key_move(project, &board, Uuid::from_u128(issue), card_move, key()),
                Ok(None),
                "#{issue} {card_move:?} is at its edge"
            );
        }
    }

    #[test]
    fn a_move_to_the_end_of_a_truncated_column_is_refused_locally() {
        use IssueBoardColumnV1::Backlog;
        let mut board = board(vec![card(1, Backlog), card(2, Backlog)]);
        board.columns[0].next_cursor = Some(IssueBoardCursorV1 {
            rank: "m3".to_string(),
            display_number: 2,
        });
        let error = issue_board_key_move(
            Uuid::from_u128(9),
            &board,
            Uuid::from_u128(1),
            IssueBoardCardMove::Down,
            "key".to_string(),
        )
        .unwrap_err();
        assert!(error.contains("Backlog has more cards"), "{error}");
    }

    #[test]
    fn pipeline_and_refusal_texts_name_the_live_state() {
        let mut live = card(5, IssueBoardColumnV1::Landing);
        live.worker = Some(IssueBoardWorkerV1 {
            session_id: Uuid::from_u128(50),
            provider: "Codex".to_string(),
            model: Some("gpt".to_string()),
            status: "Running".to_string(),
        });
        live.job = Some(IssueBoardJobV1 {
            job_id: Uuid::from_u128(51),
            kind: "test".to_string(),
            state: "running".to_string(),
            scoped_test: true,
        });
        live.queue = Some(IssueBoardQueueEntryV1 {
            entry_id: Uuid::from_u128(52),
            state: "gating".to_string(),
            sequence: 12,
        });
        live.open_blockers = 2;
        assert_eq!(
            issue_board_pipeline_text(&live),
            "Codex gpt · Running · scoped_test: running · Queue #12: gating · 2 open blockers"
        );
        let refusal = IssueBoardMoveRefusalV1 {
            code: IssueBoardMoveRefusalCodeV1::DerivedColumn,
            issue_id: live.issue_id,
            from_column: Some(IssueBoardColumnV1::Ready),
            to: IssueBoardMoveTargetV1::Landing,
            reason: "landing is derived from live daemon state".to_string(),
            next_action: "move within it".to_string(),
        };
        assert_eq!(
            issue_board_refusal_text(&refusal),
            "Move refused (derived_column): landing is derived from live daemon state — move within it"
        );
    }

    /// A Backlog card with the given priority and labels.
    fn laned(number: i64, priority: Option<u8>, labels: &[&str]) -> IssueBoardCardV1 {
        let mut laned = card(number, IssueBoardColumnV1::Backlog);
        laned.priority = priority;
        laned.labels = labels.iter().map(|label| (*label).to_string()).collect();
        laned
    }

    fn numbers(cards: &[&IssueBoardCardV1]) -> Vec<i64> {
        cards.iter().map(|card| card.display_number).collect()
    }

    /// Lanes regroup a column without touching the rank order inside a lane.
    #[test]
    fn lanes_group_cards_and_keep_rank_order_inside_each() {
        let cards = vec![
            laned(1, Some(3), &["zeta"]),
            laned(2, None, &[]),
            laned(3, Some(1), &["alpha", "zeta"]),
            laned(4, Some(3), &[]),
            laned(5, Some(1), &["beta"]),
        ];
        let none = issue_board_lane_cards(&cards, IssueBoardLane::None);
        assert_eq!(numbers(&none), [1, 2, 3, 4, 5]);
        let by_priority = issue_board_lane_cards(&cards, IssueBoardLane::Priority);
        assert_eq!(
            numbers(&by_priority),
            [3, 5, 1, 4, 2],
            "P1, P3, no priority"
        );
        let by_label = issue_board_lane_cards(&cards, IssueBoardLane::Label);
        assert_eq!(
            numbers(&by_label),
            [3, 5, 1, 2, 4],
            "alpha, beta, zeta, then no label"
        );
        assert_eq!(
            issue_board_lane_header(IssueBoardLane::Priority, &cards[0]).as_deref(),
            Some("P3")
        );
        assert_eq!(
            issue_board_lane_header(IssueBoardLane::Label, &cards[3]).as_deref(),
            Some("No label")
        );
        assert_eq!(
            issue_board_lane_header(IssueBoardLane::None, &cards[0]),
            None
        );
        assert_eq!(IssueBoardLane::None.next(), IssueBoardLane::Priority);
        assert_eq!(IssueBoardLane::Priority.next(), IssueBoardLane::Label);
        assert_eq!(IssueBoardLane::Label.next(), IssueBoardLane::None);
    }

    /// `j`/`k` follow the order the lanes show.
    #[test]
    fn lane_navigation_follows_the_shown_order() {
        let board = board(vec![
            laned(1, Some(3), &[]),
            laned(2, Some(1), &[]),
            laned(3, Some(3), &[]),
        ]);
        let start = IssueBoardSelection {
            column: Some(IssueBoardColumnV1::Backlog),
            issue_id: id(2),
        };
        let down = navigate_issue_board_in_lane(&board, &start, IssueBoardLane::Priority, 0, 1);
        assert_eq!(
            down.issue_id,
            id(1),
            "P1 first, then the P3 cards in rank order"
        );
        let plain = navigate_issue_board_in_lane(&board, &start, IssueBoardLane::None, 0, 1);
        assert_eq!(plain.issue_id, id(3), "without lanes the rank order holds");
    }

    /// `J`/`K` reorder among the card's lane peers; the request names real
    /// neighbours of the column.
    #[test]
    fn lane_reorder_names_column_neighbours_among_the_lane_peers() {
        // Column rank order: 1 (P3), 2 (P1), 3 (P3), 4 (P1).
        let board = board(vec![
            laned(1, Some(3), &[]),
            laned(2, Some(1), &[]),
            laned(3, Some(3), &[]),
            laned(4, Some(1), &[]),
        ]);
        let project = Uuid::from_u128(9);
        let key = || "key".to_string();
        let down = issue_board_key_move_in_lane(
            project,
            &board,
            Uuid::from_u128(1),
            IssueBoardCardMove::Down,
            IssueBoardLane::Priority,
            key(),
        )
        .expect("shaped")
        .expect("a move");
        assert_eq!(
            down.after_issue_id,
            Some(Uuid::from_u128(3)),
            "card 1 goes just below its P3 peer 3"
        );
        assert_eq!(down.before_issue_id, Some(Uuid::from_u128(4)));
        let up = issue_board_key_move_in_lane(
            project,
            &board,
            Uuid::from_u128(4),
            IssueBoardCardMove::Up,
            IssueBoardLane::Priority,
            key(),
        )
        .expect("shaped")
        .expect("a move");
        assert_eq!(
            up.before_issue_id,
            Some(Uuid::from_u128(2)),
            "above its P1 peer"
        );
        let edge = issue_board_key_move_in_lane(
            project,
            &board,
            Uuid::from_u128(3),
            IssueBoardCardMove::Down,
            IssueBoardLane::Priority,
            key(),
        )
        .expect("shaped");
        assert_eq!(edge, None, "the last card of its lane stays put");
    }

    #[test]
    fn wip_limits_step_through_and_mark_an_over_limit_column() {
        assert_eq!(next_issue_board_wip(None), Some(3));
        assert_eq!(next_issue_board_wip(Some(3)), Some(5));
        assert_eq!(
            next_issue_board_wip(Some(13)),
            None,
            "after the last step: off"
        );
        assert!(!issue_board_over_wip(None, 99), "off never marks");
        assert!(
            !issue_board_over_wip(Some(3), 3),
            "at the limit is not over"
        );
        assert!(issue_board_over_wip(Some(3), 4));
        assert_eq!(issue_board_count_text(None, 4), "4");
        assert_eq!(issue_board_count_text(Some(5), 4), "4/5");
        assert_eq!(issue_board_count_text(Some(3), 4), "4/3 OVER");
    }
}
