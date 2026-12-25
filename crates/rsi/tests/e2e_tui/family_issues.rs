//! #1380 STEP 8, family case C5: Issues and to-dos (hub #9532).
//!
//! Methods the terminal sends for the Issues workspace: `CreateIssueV2`,
//! `GetIssueInProject`, `ListIssuesPage`, `UpdateIssue`, `UpdateIssueStatusV2`,
//! `ListIssueDependencies`, `AddIssueDependency`, `RemoveIssueDependency`,
//! `ListIssueEventsV2`, `ListIssueHandoffs`, `ArchiveIssue`, `RestoreIssue`,
//! `GetIssueBoard` and `MoveIssue`; and for the to-do panel
//! `OperatorTodoList`, `OperatorTodoClose` and `OperatorTodoReopen`
//! (`OperatorTodoNote` is sent only by `seed todo run`, so the case sends it
//! through the harness client).
//!
//! RENAME CANDIDATES. The hub serves to-dos from Issues (an Issue assigned to
//! `operator`, to-do key `issue-<n>`; hub BRIEF 17) and may rename the
//! methods. Every step whose method the terminal sends under another name than
//! the hub's is marked `[rename candidate]` in its detail, and the report
//! names them. Today the terminal sends the V2 names (`CreateIssueV2`,
//! `UpdateIssueStatusV2`, `ListIssueEventsV2`) and the four `OperatorTodo*`
//! names; the terminal is then changed to follow, not the other way round.
//!
//! The case does what an operator does and then reads the daemon:
//!
//! - opens the project's Issues workspace (`<Space>i`), the list, the
//!   inspector (`Enter`), the jump by number (`#`, `:issue N`);
//! - creates an Issue in the form (`n`, title, Ctrl-Enter) and edits it (`e`);
//! - cancels it (`dd`), archives it (`A`, Enter) and restores it (`U`);
//! - adds a dependency in the form (`b`) and removes it (the harness client);
//! - opens the board (`v`) and moves a card (`L`);
//! - lists the to-do the daemon serves from an Issue, sees the badge and the
//!   panel beside a session's detail, marks it done (`<Space>dd`, `y`) and
//!   undoes that (`<Space>du`).
//!
//! The reference is the old daemon at 54767c1d6148 (TERMINAL-LANE.md, "STEP 8
//! part 2"). Gated like every other case (`RSI_E2E=1`); compiled and never run
//! by the terminal lane.
use super::family_support::{
    Case, Fault, Seen, Walk, launch, run_family_case, select_row, unserved_in_screen,
    wait_completed,
};
use super::*;
use rsi_common::issue_workspace::{
    GetIssueBoardRequestV1, GetIssueInProjectRequestV1, IssueBoardColumnV1,
    IssueDependencyDirectionV1, IssueDependencyMutationRequestV1, IssueWorkspaceReadinessFilterV1,
    IssueWorkspaceSortV1, ListIssueDependenciesRequestV1, ListIssueHandoffsRequestV1,
    ListIssuesPageRequestV1, PageDirectionV1,
};
use rsi_common::operator_todos::OperatorTodoStatusV1;
use rsi_common::types::{Issue, IssueArchiveFilterV1, IssueStatus};
use std::future::Future;
use std::pin::Pin;
use std::result::Result;

/// The methods of this family.
const FAMILY: &[&str] = &[
    "CreateProject",
    "CreateIssueV2",
    "GetIssueInProject",
    "ListIssuesPage",
    "UpdateIssue",
    "UpdateIssueStatusV2",
    "ListIssueDependencies",
    "AddIssueDependency",
    "RemoveIssueDependency",
    "ListIssueEventsV2",
    "ListIssueHandoffs",
    "ArchiveIssue",
    "RestoreIssue",
    "GetIssueBoard",
    "MoveIssue",
    "OperatorTodoList",
    "OperatorTodoClose",
    "OperatorTodoReopen",
    "OperatorTodoNote",
];
const PROJECT_NAME: &str = "issues family project";
const SESSION_QUERY: &str = "issues case row";
// Short: a card title is cut to its column, about 11 cells.
const ALPHA: &str = "Alpha card";
const BRAVO: &str = "Bravo card";
const TODO_TITLE: &str = "Operator todo needle";
const CREATED: &str = "Form made card";
const EDITED: &str = "Form edited card";
/// What the terminal says of an Issue the workspace cannot read.
const UNAVAILABLE: [&str; 2] = ["Issues unavailable", "NO PROJECT SELECTED"];
const SETTLE: Duration = Duration::from_millis(900);
const RENAME: &str = " [rename candidate]";

#[derive(Default)]
struct State {
    project: Option<uuid::Uuid>,
    alpha: Option<Issue>,
    bravo: Option<Issue>,
    todo: Option<Issue>,
    created: Option<Issue>,
    session: Option<uuid::Uuid>,
    todo_id: Option<uuid::Uuid>,
}

fn project_of(state: &State) -> Result<uuid::Uuid, Fault> {
    state
        .project
        .ok_or_else(|| Fault::failed("no project was created"))
}

/// `Ctrl-Enter`, the Issue form's save key. The terminal asks the keyboard for
/// the disambiguated escape codes (main.rs), so the CSI-u form reaches it.
async fn ctrl_enter(case: &Case) -> Result<(), Fault> {
    case.term
        .send_raw(b"\x1b[13;5u")
        .await
        .map(|_| ())
        .map_err(|error| Fault::failed(format!("Ctrl-Enter: {error:?}")))
}

fn issue_request(
    project_id: uuid::Uuid,
    title: &str,
    priority: u8,
    assignee: Option<&str>,
    key: &str,
) -> rsi_common::issue_workspace::CreateIssueV2RequestV1 {
    rsi_common::issue_workspace::CreateIssueV2RequestV1 {
        project_id,
        title: title.to_string(),
        body: "A card of the Issues family case".to_string(),
        priority: Some(priority),
        labels: vec!["family".to_string()],
        assignee: assignee.map(str::to_string),
        idempotency_key: key.to_string(),
    }
}

/// Every Issue of the project the daemon lists, archived ones included.
async fn all_issues(
    client: &mut DaemonClient,
    project_id: uuid::Uuid,
) -> Result<Vec<Issue>, Fault> {
    let page = client
        .list_issues_page(ListIssuesPageRequestV1 {
            project_id,
            statuses: Vec::new(),
            priorities: Vec::new(),
            readiness: IssueWorkspaceReadinessFilterV1::Any,
            assignee: None,
            unassigned: false,
            labels_all: Vec::new(),
            labels_any: Vec::new(),
            provenance: Vec::new(),
            query: None,
            archive: IssueArchiveFilterV1::All,
            sort: IssueWorkspaceSortV1::DisplayNumberAsc,
            direction: PageDirectionV1::Forward,
            cursor: None,
            limit: 100,
            initiative_id: None,
        })
        .await?;
    Ok(page.rows.into_iter().map(|row| row.issue).collect())
}

/// The Issue as the daemon holds it, read by id.
async fn issue_now(
    client: &mut DaemonClient,
    project_id: uuid::Uuid,
    id: uuid::Uuid,
) -> Result<Issue, Fault> {
    client
        .get_issue_in_project(GetIssueInProjectRequestV1 {
            project_id,
            issue_id: id,
        })
        .await?
        .map(|row| row.issue)
        .ok_or_else(|| Fault::failed("GetIssueInProject does not find the Issue"))
}

/// Wait until `holds` is true of the Issue as the daemon holds it.
async fn issue_holds(
    client: &mut DaemonClient,
    project_id: uuid::Uuid,
    id: uuid::Uuid,
    what: &str,
    holds: impl Fn(&Issue) -> bool,
) -> Result<Issue, Fault> {
    let deadline = tokio::time::Instant::now() + super::family_support::WINDOW;
    loop {
        let issue = issue_now(client, project_id, id).await?;
        if holds(&issue) {
            return Ok(issue);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Fault::failed(format!(
                "the daemon never held {what}: status {:?}, title {:?}, archived {:?}",
                issue.status, issue.title, issue.archived_at
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The unserved methods the screen names, as a fault, when there are any.
fn screen_unserved(screen: &str, what: &str) -> Result<(), Fault> {
    let named = unserved_in_screen(screen);
    if named.is_empty() {
        return Ok(());
    }
    Err(Fault::Unserved(
        named.clone(),
        format!("{what} showed the one line for {}", named.join(", ")),
    ))
}

// ---------------------------------------------------------------------------
// Setup and the workspace
// ---------------------------------------------------------------------------

/// A project and three Issues through the harness client; the third is the
/// operator's to-do (assignee `operator`, the hub's marker).
async fn setup(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let repo = case.daemon.prepare_project()?;
    let project = case
        .client
        .create_project(PROJECT_NAME, Some(repo.as_path()), None, None)
        .await?;
    state.project = Some(project.id);
    let alpha = case
        .client
        .create_issue_v2(issue_request(project.id, ALPHA, 3, None, "fam-alpha-v1"))
        .await?
        .issue;
    let bravo = case
        .client
        .create_issue_v2(issue_request(project.id, BRAVO, 3, None, "fam-bravo-v1"))
        .await?
        .issue;
    let todo = case
        .client
        .create_issue_v2(issue_request(
            project.id,
            TODO_TITLE,
            1,
            Some("operator"),
            "fam-todo-v1",
        ))
        .await?
        .issue;
    let detail = format!(
        "project {} with Issues #{}, #{} and the to-do Issue #{}",
        project.id, alpha.display_number, bravo.display_number, todo.display_number
    );
    state.alpha = Some(alpha);
    state.bravo = Some(bravo);
    state.todo = Some(todo);
    Ok(detail)
}

/// Enter the project's workspace and open its Issues (`<Space>i`).
async fn open_workspace(case: &mut Case) -> Result<String, Fault> {
    // Setup used a separate client after startup. An operator CreateProject
    // sends no push event, so refresh the session list's project metadata.
    case.to_main().await?;
    case.key(Key::Char('r')).await?;
    case.wait_for("Navigation data refreshed").await?;
    case.keys(" p").await?;
    case.wait_for(" Workspaces ").await?;
    case.wait_for(&format!("■ {PROJECT_NAME}")).await?;
    case.keys(PROJECT_NAME).await?;
    case.wait_for(&format!("> {PROJECT_NAME}")).await?;
    case.shot("issues-project-picker").await?;
    case.key(Key::Enter).await?;
    case.wait_for(&format!("{PROJECT_NAME} / Sessions")).await?;
    case.shot("issues-project-workspace").await?;
    case.keys(" i").await?;
    let seen = case
        .await_seen(ALPHA, &["ListIssuesPage"], &UNAVAILABLE)
        .await?;
    let screen = case.shot("issues-list").await?;
    seen.into_result("the Issues workspace lists the project's Issues")?;
    if !screen.contains(BRAVO) {
        return Err(Fault::failed(format!(
            "the list shows {ALPHA:?} but not {BRAVO:?}; screen:\n{screen}"
        )));
    }
    Ok("the list shows both cards [ListIssuesPage]".to_string())
}

/// `#` then the number: the inspector opens on that Issue.
async fn jump_to(case: &Case, number: i64) -> Result<Seen, Fault> {
    case.key(Key::Char('#')).await?;
    case.wait_for("Go to Issue").await?;
    case.keys(&number.to_string()).await?;
    case.key(Key::Enter).await?;
    Ok(case
        .await_seen(
            &format!("Inspector \u{b7} #{number}"),
            &["GetIssueInProject", "ListIssuesPage"],
            // The intentionally missing #999999 leaves a notice over later jumps.
            &[&format!("No Issue #{number} in this project")],
        )
        .await?)
}

/// The inspector of the first card: what it asks of the daemon on opening
/// (`GetIssueInProject`, `ListIssueEventsV2`, `ListIssueHandoffs`,
/// `ListIssueDependencies`) must not show a one-line refusal.
async fn inspector(case: &mut Case, state: &State) -> Result<String, Fault> {
    let alpha = state
        .alpha
        .as_ref()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    let seen = jump_to(case, alpha.display_number).await?;
    tokio::time::sleep(SETTLE).await;
    let screen = case.shot("issue-inspector").await?;
    seen.into_result("")?;
    screen_unserved(&screen, "the inspector")?;
    Ok(format!(
        "the inspector opened on #{} and named no unserved method; it asks \
         GetIssueInProject, ListIssueEventsV2{RENAME}, ListIssueHandoffs, ListIssueDependencies",
        alpha.display_number
    ))
}

/// Handoffs are written by agents; the terminal only reads them. The daemon is
/// asked for the first page the way the inspector does.
async fn handoffs(case: &mut Case, state: &State) -> Result<String, Fault> {
    let project = project_of(state)?;
    let alpha = state
        .alpha
        .as_ref()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    let page = case
        .client
        .list_issue_handoffs(ListIssueHandoffsRequestV1 {
            project_id: project,
            issue_id: alpha.id,
            after_sequence: None,
            limit: 20,
        })
        .await?;
    let screen = case.screen().await;
    let heading = screen.contains("HANDOFFS AND REVIEWS");
    Ok(format!(
        "ListIssueHandoffs answers {} handoff(s) (total {}); the inspector's HANDOFFS AND REVIEWS heading is {}",
        page.handoffs.len(),
        page.total,
        if heading {
            "shown"
        } else {
            "not shown (no handoffs yet)"
        }
    ))
}

/// The jump: a known number opens it, an unknown one says so, `:issue N` is
/// the same jump from the command line.
async fn jump(case: &mut Case, state: &State) -> Result<String, Fault> {
    let bravo = state
        .bravo
        .as_ref()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    let known = jump_to(case, bravo.display_number).await?;
    case.shot("issue-jump-known").await?;
    known.into_result("")?;
    case.keys("#").await?;
    case.keys("999999").await?;
    case.key(Key::Enter).await?;
    let unknown = case
        .await_seen("No Issue #999999", &["GetIssueInProject"], &[])
        .await?;
    case.shot("issue-jump-unknown").await?;
    unknown.into_result("")?;
    case.keys(&format!(":issue {}", bravo.display_number))
        .await?;
    case.key(Key::Enter).await?;
    let command = case
        .await_seen(
            &format!("Inspector \u{b7} #{}", bravo.display_number),
            &["GetIssueInProject"],
            &["Not an Issue number"],
        )
        .await?;
    case.shot("issue-jump-command").await?;
    command.into_result("`#`, an unknown number and `:issue N` all behave")
}

// ---------------------------------------------------------------------------
// The form, the lifecycle
// ---------------------------------------------------------------------------

/// `n`, the title, Ctrl-Enter: `CreateIssueV2` (the old daemon allocates the
/// next display number and answers the Issue and its event).
async fn create_form(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let project = project_of(state)?;
    case.escape().await?;
    case.key(Key::Char('n')).await?;
    case.wait_for(" Create Issue ").await?;
    case.keys(CREATED).await?;
    case.wait_for(CREATED).await?;
    case.shot("issue-form-new").await?;
    ctrl_enter(case).await?;
    // The typed title alone is already visible in the editor. Wait for
    // the three setup rows to become four before reading the saved row.
    let seen = case
        .await_seen(
            "4 on this page",
            &["CreateIssueV2"],
            &["SAVE DISABLED", "RETRY ENVELOPE FROZEN", "Save failed"],
        )
        .await?;
    seen.into_result("")?;
    case.wait_for(CREATED).await?;
    case.shot("issue-created").await?;
    let issues = all_issues(&mut case.client, project).await?;
    let created = issues
        .into_iter()
        .find(|issue| issue.title == CREATED)
        .ok_or_else(|| Fault::failed("ListIssuesPage does not list the Issue the form saved"))?;
    let detail = format!(
        "the daemon lists #{} {CREATED:?}, status {:?}{RENAME}",
        created.display_number, created.status
    );
    state.created = Some(created);
    Ok(detail)
}

/// `e` on the Issue: the form opens on its title; the title is replaced and
/// saved with Ctrl-Enter (`UpdateIssue` with the row version the terminal
/// read).
async fn update_form(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let project = project_of(state)?;
    let created = state
        .created
        .clone()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    // Saving Create returns to the table. Escape here would leave Issues.
    let seen = jump_to(case, created.display_number).await?;
    seen.into_result("")?;
    case.key(Key::Char('e')).await?;
    case.wait_for(" Edit Issue ").await?;
    for _ in 0..CREATED.chars().count() {
        case.key(Key::Backspace).await?;
    }
    case.keys(EDITED).await?;
    case.wait_for(EDITED).await?;
    case.shot("issue-form-edit").await?;
    ctrl_enter(case).await?;
    let seen = case
        .await_seen(
            &format!("Inspector · #{}", created.display_number),
            &["UpdateIssue"],
            &["SAVE DISABLED", "RETRY ENVELOPE FROZEN", "Save failed"],
        )
        .await?;
    seen.into_result("")?;
    case.wait_for(EDITED).await?;
    case.shot("issue-updated").await?;
    let held = issue_holds(
        &mut case.client,
        project,
        created.id,
        "the edited title",
        |issue| issue.title == EDITED,
    )
    .await?;
    state.created = Some(held.clone());
    Ok(format!(
        "the daemon holds the new title at row version {} (was {})",
        held.row_version, created.row_version
    ))
}

/// `dd` cancels the selected Issue (`UpdateIssueStatusV2 {status: cancelled}`);
/// the first `d` says "CANCEL #N - press d again".
async fn cancel(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let project = project_of(state)?;
    let created = state
        .created
        .clone()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    case.escape().await?;
    let seen = jump_to(case, created.display_number).await?;
    seen.into_result("")?;
    case.keys("dd").await?;
    let seen = case
        .await_seen(
            "Cancelled",
            &["UpdateIssueStatusV2"],
            &["RETRY ENVELOPE FROZEN"],
        )
        .await?;
    case.shot("issue-cancelled").await?;
    seen.into_result("")?;
    let held = issue_holds(
        &mut case.client,
        project,
        created.id,
        "the Cancelled status",
        |issue| issue.status == IssueStatus::Cancelled,
    )
    .await?;
    state.created = Some(held);
    Ok(format!("the daemon holds the Issue Cancelled{RENAME}"))
}

/// `A`, then Enter to confirm: `ArchiveIssue`; the Issue leaves the default
/// list but the daemon still has it, with `archived_at` set.
async fn archive(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let project = project_of(state)?;
    let created = state
        .created
        .clone()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    case.key(Key::Char('A')).await?;
    case.wait_for("ARCHIVE #").await?;
    case.key(Key::Enter).await?;
    tokio::time::sleep(SETTLE).await;
    case.shot("issue-archived").await?;
    let screen = case.screen().await;
    screen_unserved(&screen, "the archive")?;
    let held = issue_holds(
        &mut case.client,
        project,
        created.id,
        "archived_at",
        |issue| issue.archived_at.is_some(),
    )
    .await?;
    state.created = Some(held);
    Ok("the daemon holds the Issue archived".to_string())
}

/// `#N` reaches an archived Issue; `U` restores it (`RestoreIssue`).
async fn restore(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let project = project_of(state)?;
    let created = state
        .created
        .clone()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    case.escape().await?;
    let seen = jump_to(case, created.display_number).await?;
    seen.into_result("")?;
    case.key(Key::Char('U')).await?;
    tokio::time::sleep(SETTLE).await;
    case.shot("issue-restored").await?;
    let screen = case.screen().await;
    screen_unserved(&screen, "the restore")?;
    let held = issue_holds(
        &mut case.client,
        project,
        created.id,
        "archived_at cleared",
        |issue| issue.archived_at.is_none(),
    )
    .await?;
    state.created = Some(held);
    Ok("the daemon holds the Issue restored (not archived)".to_string())
}

/// `b` on Alpha: the dependency form (direction blocked-by, then the Issue by
/// a word of its title, then the candidate): `AddIssueDependency`. The daemon
/// is read with `ListIssueDependencies`; the removal is sent by the harness
/// client (the form's Ctrl-D path is not driven).
async fn dependency(case: &mut Case, state: &State) -> Result<String, Fault> {
    let project = project_of(state)?;
    let alpha = state
        .alpha
        .clone()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    let bravo = state
        .bravo
        .clone()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    case.escape().await?;
    let seen = jump_to(case, alpha.display_number).await?;
    seen.into_result("")?;
    case.key(Key::Char('b')).await?;
    case.wait_for(" Dependencies Issue ").await?;
    case.key(Key::Tab).await?;
    case.keys("Bravo").await?;
    tokio::time::sleep(SETTLE).await;
    case.key(Key::Tab).await?;
    case.shot("issue-form-dependency").await?;
    ctrl_enter(case).await?;
    tokio::time::sleep(SETTLE).await;
    let screen = case.shot("issue-dependency-saved").await?;
    screen_unserved(&screen, "the dependency form")?;
    let request = |direction| ListIssueDependenciesRequestV1 {
        project_id: project,
        issue_id: alpha.id,
        direction,
        page_direction: PageDirectionV1::Forward,
        cursor: None,
        limit: 50,
    };
    let page = case
        .client
        .list_issue_dependencies(request(IssueDependencyDirectionV1::BlockedBy))
        .await?;
    if !page
        .items
        .iter()
        .any(|item| item.related_issue.id == bravo.id)
    {
        return Err(Fault::failed(format!(
            "ListIssueDependencies (blocked-by) of #{} does not list #{}; it lists {} item(s)",
            alpha.display_number,
            bravo.display_number,
            page.items.len()
        )));
    }
    case.client
        .remove_issue_dependency(IssueDependencyMutationRequestV1 {
            project_id: project,
            issue_id: alpha.id,
            depends_on_id: bravo.id,
        })
        .await?;
    let after = case
        .client
        .list_issue_dependencies(request(IssueDependencyDirectionV1::BlockedBy))
        .await?;
    if after
        .items
        .iter()
        .any(|item| item.related_issue.id == bravo.id)
    {
        return Err(Fault::failed(
            "RemoveIssueDependency answered but the dependency is still listed",
        ));
    }
    Ok(format!(
        "the form added #{} as a blocker of #{} and the harness client removed it",
        bravo.display_number, alpha.display_number
    ))
}

// ---------------------------------------------------------------------------
// The board
// ---------------------------------------------------------------------------

async fn board_columns(
    client: &mut DaemonClient,
    project_id: uuid::Uuid,
) -> Result<Vec<(i64, IssueBoardColumnV1)>, Fault> {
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

/// `v` opens the board ("Board [Live]"): the cards sit where the daemon puts
/// them (`GetIssueBoard`). `L` sends the first Backlog card to Ready
/// (`MoveIssue`); the daemon's board is read again.
async fn board(case: &mut Case, state: &State) -> Result<String, Fault> {
    let project = project_of(state)?;
    let alpha = state
        .alpha
        .clone()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    let bravo = state
        .bravo
        .clone()
        .ok_or_else(|| Fault::failed("no Issue was created"))?;
    // A failed dependency step can leave its form above the inspector.
    // The board opens with either focus, but L requires table focus.
    if case.screen().await.contains(" Dependencies Issue ") {
        case.escape().await?;
    }
    if case.screen().await.contains("Inspector · #") {
        case.escape().await?;
    }
    case.key(Key::Char('v')).await?;
    let seen = case
        .await_seen("Board [Live]", &["GetIssueBoard"], &UNAVAILABLE)
        .await?;
    case.shot("issue-board").await?;
    seen.into_result("")?;
    let before = board_columns(&mut case.client, project).await?;
    for number in [alpha.display_number, bravo.display_number] {
        if !before.contains(&(number, IssueBoardColumnV1::Backlog)) {
            return Err(Fault::failed(format!(
                "GetIssueBoard does not put #{number} in Backlog: {before:?}"
            )));
        }
    }
    // The table selection follows Alpha onto the board.
    case.wait_for(&format!("▌#{} P3 {ALPHA}", alpha.display_number))
        .await?;
    case.key(Key::Char('L')).await?;
    let deadline = tokio::time::Instant::now() + super::family_support::WINDOW;
    let after = loop {
        let now = board_columns(&mut case.client, project).await?;
        let ready = now
            .iter()
            .filter(|(number, column)| {
                [alpha.display_number, bravo.display_number].contains(number)
                    && *column == IssueBoardColumnV1::Ready
            })
            .count();
        if ready == 1 {
            break now;
        }
        if tokio::time::Instant::now() >= deadline {
            let screen = case.screen().await;
            return Err(Fault::failed(format!(
                "no card reached Ready after L: {now:?}; screen:\n{screen}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    case.wait_for(&format!("Moved #{} to Ready", alpha.display_number))
        .await?;
    case.shot("issue-board-moved").await?;
    case.key(Key::Char('v')).await?;
    Ok(format!("one card moved Backlog to Ready: {after:?}"))
}

// ---------------------------------------------------------------------------
// To-dos served as Issues
// ---------------------------------------------------------------------------

/// The to-do the hub serves from the Issue assigned to `operator`: the daemon
/// lists it through `OperatorTodoList` with the key `issue-<n>`, and the
/// terminal shows the badge (`1 todo`).
async fn todo_listed(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let todo_issue = state
        .todo
        .clone()
        .ok_or_else(|| Fault::failed("no to-do Issue was created"))?;
    let list = case.client.list_operator_todos(None).await?;
    let item = list
        .open
        .iter()
        .find(|item| item.title == TODO_TITLE)
        .ok_or_else(|| {
            Fault::failed(format!(
                "OperatorTodoList does not list the Issue assigned to operator ({} open item(s)); \
                 the hub serves it with the key issue-{}",
                list.open.len(),
                todo_issue.display_number
            ))
        })?;
    let expected = format!("issue-{}", todo_issue.display_number);
    if item.todo_key != expected {
        return Err(Fault::failed(format!(
            "the to-do's key is {:?}, the hub serves {expected:?}",
            item.todo_key
        )));
    }
    state.todo_id = Some(item.id);
    case.to_main().await?;
    let seen = case
        .await_seen("1 todo", &["OperatorTodoList"], &[])
        .await?;
    case.shot("todo-badge").await?;
    seen.into_result("")?;
    Ok(format!(
        "OperatorTodoList lists {TODO_TITLE:?} with key {} and the badge says 1 todo{RENAME}",
        item.todo_key
    ))
}

async fn open_todo_detail(case: &Case) -> Result<(), Fault> {
    case.to_main().await?;
    case.wait_for(SESSION_QUERY).await?;
    select_row(&case.term, SESSION_QUERY).await?;
    case.key(Key::Enter).await?;
    Ok(())
}

/// The panel sits beside a session's detail: launch a session, open it,
/// wait for "To-do · 1 open".
async fn todo_panel(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let id = launch(&mut case.client, &case.daemon.work, SESSION_QUERY).await?;
    state.session = Some(id);
    wait_completed(&mut case.client, id).await?;
    open_todo_detail(case).await?;
    let seen = case
        .await_seen("To-do \u{b7} 1 open", &["OperatorTodoList"], &[])
        .await?;
    let screen = case.shot("todo-panel").await?;
    seen.into_result("")?;
    if !screen.contains(TODO_TITLE) {
        return Err(Fault::failed(format!(
            "the panel is open but does not show {TODO_TITLE:?}; screen:\n{screen}"
        )));
    }
    Ok(format!(
        "the panel shows the to-do beside the session's detail{RENAME}"
    ))
}

/// `OperatorTodoNote` is sent only by `seed todo run`; the harness client
/// sends it and the daemon must answer the item and keep it open.
async fn todo_note(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = state
        .todo_id
        .ok_or_else(|| Fault::failed("the to-do was not listed"))?;
    let item = case
        .client
        .note_operator_todo(id, "noted by the family case".to_string())
        .await?;
    if item.status != OperatorTodoStatusV1::Open {
        return Err(Fault::failed(format!(
            "a note closed the to-do: status {:?}",
            item.status
        )));
    }
    Ok(format!(
        "OperatorTodoNote kept the item open; evidence {:?} (sent by the harness client, the terminal sends it only from `seed todo run`){RENAME}",
        item.evidence
    ))
}

/// `<Space>dd` asks first ("y/Enter yes"); `y` sends `OperatorTodoClose
/// {status: done}`; the daemon lists the item closed as Done.
async fn todo_done(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = state
        .todo_id
        .ok_or_else(|| Fault::failed("the to-do was not listed"))?;
    // Enter opened the detail in Standard editing mode with composer focus.
    case.escape().await?;
    case.keys(" dd").await?;
    case.wait_for(&format!("Mark done “{TODO_TITLE}”?  y/Enter yes"))
        .await?;
    case.shot("todo-confirm").await?;
    let pending = case.client.list_operator_todos(None).await?;
    if !pending.open.iter().any(|item| item.id == id) {
        return Err(Fault::failed("the to-do closed before confirmation"));
    }
    case.key(Key::Char('y')).await?;
    let deadline = tokio::time::Instant::now() + super::family_support::WINDOW;
    loop {
        let list = case
            .client
            .list_operator_todos(Some(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH))
            .await?;
        let closed = list.recently_closed.iter().find(|item| item.id == id);
        if let Some(item) = closed {
            if item.status != OperatorTodoStatusV1::Done {
                return Err(Fault::failed(format!(
                    "the item closed with status {:?}, not Done",
                    item.status
                )));
            }
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let screen = case.screen().await;
            return Err(Fault::failed(format!(
                "the daemon never listed the to-do closed; screen:\n{screen}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Escape left the detail. Read the close notice on the session list,
    // then reopen the detail to check the panel against the daemon.
    case.wait_for("To-do marked done").await?;
    open_todo_detail(case).await?;
    case.wait_for("To-do · 0 open").await?;
    case.shot("todo-done").await?;
    Ok(format!("the daemon lists the to-do closed as Done{RENAME}"))
}

/// `<Space>du` reopens it (`OperatorTodoReopen`; "Restored to-do: <title>"):
/// the old daemon makes a new open row, the hub's reopens the Issue, so the
/// case follows the title, not the id.
async fn todo_undo(case: &mut Case) -> Result<String, Fault> {
    case.escape().await?;
    case.keys(" du").await?;
    let seen = case
        .await_seen(
            &format!("Restored to-do: {TODO_TITLE}"),
            &["OperatorTodoReopen"],
            &["Undo failed", "Nothing to undo"],
        )
        .await?;
    seen.into_result("")?;
    case.wait_for("1 todo").await?;
    open_todo_detail(case).await?;
    case.wait_for("To-do · 1 open").await?;
    case.wait_for(TODO_TITLE).await?;
    case.shot("todo-undone").await?;
    let list = case.client.list_operator_todos(None).await?;
    if !list.open.iter().any(|item| item.title == TODO_TITLE) {
        return Err(Fault::failed(
            "the terminal said the to-do was restored but the daemon does not list it open",
        ));
    }
    Ok(format!("the daemon lists the to-do open again{RENAME}"))
}

// ---------------------------------------------------------------------------

async fn walk(case: &mut Case) -> E2eResult<()> {
    let mut state = State::default();
    let result = setup(case, &mut state).await;
    case.steps.record("setup-project-and-issues", result);
    if case
        .steps
        .skip_unless_passed("open-issues-workspace", "setup-project-and-issues")
    {
        return Ok(());
    }

    let result = open_workspace(case).await;
    case.steps.record("open-issues-workspace", result);
    let workspace_open = !case
        .steps
        .skip_unless_passed("issue-inspector", "open-issues-workspace");
    if workspace_open {
        let result = inspector(case, &state).await;
        case.steps.record("issue-inspector", result);
        let result = handoffs(case, &state).await;
        case.steps.record("issue-handoffs", result);
        let result = jump(case, &state).await;
        case.steps.record("issue-jump", result);

        let result = create_form(case, &mut state).await;
        case.steps.record("issue-create-form", result);
        if !case
            .steps
            .skip_unless_passed("issue-update-form", "issue-create-form")
        {
            let result = update_form(case, &mut state).await;
            case.steps.record("issue-update-form", result);
            if !case
                .steps
                .skip_unless_passed("issue-cancel", "issue-update-form")
            {
                let result = cancel(case, &mut state).await;
                case.steps.record("issue-cancel", result);
                if !case
                    .steps
                    .skip_unless_passed("issue-archive", "issue-cancel")
                {
                    let result = archive(case, &mut state).await;
                    case.steps.record("issue-archive", result);
                    if !case
                        .steps
                        .skip_unless_passed("issue-restore", "issue-archive")
                    {
                        let result = restore(case, &mut state).await;
                        case.steps.record("issue-restore", result);
                    }
                }
            }
        }
        let result = dependency(case, &state).await;
        case.steps.record("issue-dependency", result);
        let result = board(case, &state).await;
        case.steps.record("issue-board", result);
        if let Err(error) = case.leave_project(PROJECT_NAME).await {
            case.steps
                .failed("leave-issues-workspace", error.to_string());
        }
    }

    let result = todo_listed(case, &mut state).await;
    case.steps.record("todo-listed-from-issue", result);
    if !case
        .steps
        .skip_unless_passed("todo-panel", "todo-listed-from-issue")
    {
        let result = todo_panel(case, &mut state).await;
        case.steps.record("todo-panel", result);
    }
    if !case
        .steps
        .skip_unless_passed("todo-note", "todo-listed-from-issue")
    {
        let result = todo_note(case, &state).await;
        case.steps.record("todo-note", result);
    }
    if !case.steps.skip_unless_passed("todo-done", "todo-panel") {
        let result = todo_done(case, &state).await;
        case.steps.record("todo-done", result);
        if !case.steps.skip_unless_passed("todo-undo", "todo-done") {
            let result = todo_undo(case).await;
            case.steps.record("todo-undo", result);
        }
    }
    Ok(())
}

fn walk_boxed(case: &mut Case) -> Pin<Box<dyn Future<Output = E2eResult<()>> + '_>> {
    Box::pin(walk(case))
}

#[tokio::test]
async fn test_e2e_family_issues() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let walk: Walk = walk_boxed;
    run_family_case("issues", FAMILY, walk).await
}
