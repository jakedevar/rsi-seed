//! #6298 (#5433/#5430 K2): the kanban board of the Local Issues tab, end to
//! end. The operator opens the board with `v`, sees seeded cards in the column
//! the daemon derives for them, reorders one with `J`, makes one allowed move
//! with `L` (Backlog to Ready), is refused on the next `L` (Ready to Blocked is
//! derived from live state), and finishes with `D` into Done. Every claim about
//! where a card is comes from the daemon's own `GetIssueBoard`, not the screen.
use super::*;
use rsi_common::issue_workspace::{GetIssueBoardRequestV1, IssueBoardColumnV1};
use uuid::Uuid;

// Short: a card title is cut to its column, about 11 cells at 100 columns.
const FIRST_TITLE: &str = "Alpha card";
const SECOND_TITLE: &str = "Bravo card";

async fn press(term: &Terminal, key: Key) -> E2eResult<()> {
    term.send_key(key)
        .await
        .map(|_| ())
        .map_err(|e| test_error(format!("issue board key: {e:?}")))
}

async fn visible(term: &Terminal, text: &str) -> E2eResult<()> {
    term.expect(text)
        .timeout(Duration::from_secs(15))
        .await
        .map_err(|e| test_error(format!("expected {text:?}: {e:?}")))
}

async fn seed_backlog_issue(
    client: &mut DaemonClient,
    project_id: Uuid,
    title: &str,
    key: &str,
) -> E2eResult<i64> {
    Ok(client
        .create_issue_v2(CreateIssueV2RequestV1 {
            project_id,
            title: title.to_string(),
            body: "A board card that starts in Backlog".to_string(),
            priority: Some(3),
            labels: vec![TAG.to_string()],
            assignee: None,
            idempotency_key: key.to_string(),
        })
        .await?
        .issue
        .display_number)
}

/// The daemon's board: every card as (display number, column), column by
/// column in board order and rank order within a column.
async fn daemon_board(
    client: &mut DaemonClient,
    project_id: Uuid,
) -> E2eResult<Vec<(i64, IssueBoardColumnV1)>> {
    let board = client
        .get_issue_board(GetIssueBoardRequestV1 {
            project_id,
            column: None,
            after: None,
            limit: None,
            done_window_hours: None,
            initiative_id: None,
            filters: None,
        })
        .await?;
    Ok(board
        .columns
        .iter()
        .flat_map(|page| page.cards.iter())
        .map(|card| (card.display_number, card.column))
        .collect())
}

fn backlog_order(board: &[(i64, IssueBoardColumnV1)]) -> Vec<i64> {
    board
        .iter()
        .filter(|(_, column)| *column == IssueBoardColumnV1::Backlog)
        .map(|(number, _)| *number)
        .collect()
}

/// Wait until the daemon's board satisfies `ready`, or fail with the board.
async fn daemon_settles(
    client: &mut DaemonClient,
    project_id: Uuid,
    what: &str,
    ready: impl Fn(&[(i64, IssueBoardColumnV1)]) -> bool,
) -> E2eResult<Vec<(i64, IssueBoardColumnV1)>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let board = daemon_board(client, project_id).await?;
        if ready(&board) {
            return Ok(board);
        }
        if Instant::now() >= deadline {
            return Err(test_error(format!(
                "daemon board never showed {what}: {board:?}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_e2e_issue_board_reorders_moves_and_refuses() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let mut h = E2eHarness::for_first_daemon()?;
    let mut evidence = first_daemon::Evidence::from_environment()?;
    h.phase = "issue-board-daemon";
    let daemon = first_daemon::start_first_daemon(&mut h)?;
    let mut client = first_daemon::wait_until_serving(&mut h).await?;
    let repo = daemon.prepare_project()?;
    h.seed_fixture(&mut client, &repo).await?;
    let project_id = h
        .fixture
        .project_id
        .ok_or_else(|| test_error("fixture project missing"))?;
    let first =
        seed_backlog_issue(&mut client, project_id, FIRST_TITLE, "e2e-board-first-v1").await?;
    let second =
        seed_backlog_issue(&mut client, project_id, SECOND_TITLE, "e2e-board-second-v1").await?;
    let ready = h
        .fixture
        .issue_number
        .ok_or_else(|| test_error("fixture issue number missing"))?;

    let term = first_daemon::spawn_tui(&h, &daemon).await?;
    let outcome = async {
        first_daemon::answer_first_start_prompt(&term, &mut evidence).await?;
        visible(&term, "Sessions").await?;
        // Enter the fixture project so the Issues workspace is project-scoped.
        press(&term, Key::Char(' ')).await?;
        press(&term, Key::Char('p')).await?;
        visible(&term, "Workspaces").await?;
        visible(&term, PROJECT_NAME).await?;
        // Down, not `j`: the project picker types every printable key into its filter (#3288).
        press(&term, Key::Down).await?;
        press(&term, Key::Enter).await?;
        visible(&term, &format!("{PROJECT_NAME} / Sessions")).await?;
        press(&term, Key::Char(' ')).await?;
        press(&term, Key::Char('i')).await?;
        visible(&term, ISSUE_TITLE).await?;

        // The table is the default; `v` opens the board on the first
        // non-empty column, which is Backlog.
        press(&term, Key::Char('v')).await?;
        visible(&term, "Board [Live]").await?;
        visible(&term, FIRST_TITLE).await?;
        visible(&term, SECOND_TITLE).await?;
        let board = daemon_board(&mut client, project_id).await?;
        if backlog_order(&board) != [first, second] {
            return Err(test_error(format!(
                "seeded backlog cards not in rank order: {board:?}"
            )));
        }
        if !board.contains(&(ready, IssueBoardColumnV1::Ready)) {
            return Err(test_error(format!(
                "priority-2 fixture Issue #{ready} is not Ready: {board:?}"
            )));
        }

        // Swimlanes group each column (`z`), and a WIP limit (`w`) shows in
        // the column title; both are views, so nothing is written.
        press(&term, Key::Char('z')).await?;
        visible(&term, "Lanes: priority").await?;
        visible(&term, "── P3 (2)").await?;
        press(&term, Key::Char('z')).await?;
        press(&term, Key::Char('z')).await?;
        visible(&term, "Board [Live]").await?;
        press(&term, Key::Char('w')).await?;
        visible(&term, "Backlog 2/3").await?;

        // The board opens on the card the table had selected (the newest
        // Issue); `k` twice puts the cursor on the first card whatever it was.
        press(&term, Key::Char('k')).await?;
        press(&term, Key::Char('k')).await?;
        // Reorder: `J` sends the first card one place down its column.
        press(&term, Key::Char('J')).await?;
        daemon_settles(&mut client, project_id, "the reorder", |board| {
            backlog_order(board) == [second, first]
        })
        .await?;

        // An allowed move: the cursor followed the card, `L` stages it Ready.
        press(&term, Key::Char('L')).await?;
        daemon_settles(&mut client, project_id, "the move to Ready", |board| {
            board.contains(&(first, IssueBoardColumnV1::Ready))
        })
        .await?;

        // A refused move: Blocked is derived from open blockers, never set by
        // hand. The card stays Ready and the board says why.
        press(&term, Key::Char('L')).await?;
        visible(&term, "Move refused").await?;
        let board = daemon_board(&mut client, project_id).await?;
        if !board.contains(&(first, IssueBoardColumnV1::Ready)) {
            return Err(test_error(format!(
                "refused move changed #{first}: {board:?}"
            )));
        }

        // `D` closes it into Done.
        press(&term, Key::Char('D')).await?;
        daemon_settles(&mut client, project_id, "the move to Done", |board| {
            board.contains(&(first, IssueBoardColumnV1::Done))
        })
        .await?;
        visible(&term, FIRST_TITLE).await?;
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    }
    .await;
    h.final_screen_text = Some(term.screen().await.text());
    let _ = term.kill().await;
    client.disconnect();
    h.shutdown_daemon();
    let Err(error) = outcome else {
        return Ok(());
    };
    let kept = evidence.keep_failure(&h, &error.to_string())?;
    Err(test_error(format!(
        "{error}; issue board evidence: {}",
        kept.display()
    )))
}
