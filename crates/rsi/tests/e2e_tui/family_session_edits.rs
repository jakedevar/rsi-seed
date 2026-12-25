//! #1380 STEP 8, family case C3: session edits (hub #9530).
//!
//! Methods: `UpdateSessionTitle`, `TogglePin`, `ArchiveSession`,
//! `ListArchivedSessions`, `UnarchiveSession`, `MarkPendingArchive`,
//! `DeleteSession`, `ListDeletedSessions`, `UndeleteSession`, `PurgeSession`,
//! `AnswerQuestion`. The case does what an operator does and then reads the
//! daemon:
//!
//! - renames a session (`F2`), pins and unpins one (`P`);
//! - archives one (`<Space>a`), opens the archive zone (`ga`), restores the
//!   session from it (`U`), and marks a running session to archive when its
//!   turn ends (`<Space>a` on a Running row), then lets the turn finish;
//! - deletes one (`DD`), opens the trash browser (`<Space>gX`), restores the
//!   session from it (`U`), deletes it again and purges it (`D`): the seed does
//!   not serve `PurgeSession`, so the step passes on the terminal's one line
//!   for it and on the session still being in the trash;
//! - opens the question modal (`<Space>gq`) with nothing pending. Answering a
//!   question is not run: the stand-in provider cannot ask one and is not
//!   changed (see the blocked step).
//!
//! The reference is the old daemon at 54767c1d6148 (TERMINAL-LANE.md, "STEP
//! 8"). Gated like every other case (`RSI_E2E=1`); compiled and never run by
//! the terminal lane.
use super::family_support::{
    Case, Fault, MAIN_MARKER, Place, Seen, Walk, daemon_holds, find_session, launch,
    run_family_case, select_row, unserved_in_screen, wait_completed,
};
use super::first_daemon::visible;
use super::*;
use std::future::Future;
use std::pin::Pin;
use std::result::Result;

/// The methods of this family.
const FAMILY: &[&str] = &[
    "UpdateSessionTitle",
    "TogglePin",
    "ArchiveSession",
    "ListArchivedSessions",
    "UnarchiveSession",
    "MarkPendingArchive",
    "DeleteSession",
    "ListDeletedSessions",
    "UndeleteSession",
    "PurgeSession",
    "AnswerQuestion",
];
const ALPHA: &str = "edit row alpha";
const BETA: &str = "edit row beta";
/// The held session's prompt: the stand-in keeps its turn open until the
/// release file exists. Its row shows the words before the marker.
const HELD_QUERY: &str = "edit row hold FAKE_CLAUDE_HOLD";
const HELD_LABEL: &str = "edit row hold";
const TITLE: &str = "Renamed by operator";
/// The terminal's one line for the method the seed does not serve.
const PURGE_LINE: &str = "This daemon does not support purge session.";

#[derive(Default)]
struct State {
    alpha: Option<uuid::Uuid>,
    beta: Option<uuid::Uuid>,
    held: Option<uuid::Uuid>,
    /// The text of the alpha session's list row: its title once renamed.
    alpha_label: String,
}

fn alpha(state: &State) -> Result<uuid::Uuid, Fault> {
    state
        .alpha
        .ok_or_else(|| Fault::failed("the first session was not launched"))
}

fn beta(state: &State) -> Result<uuid::Uuid, Fault> {
    state
        .beta
        .ok_or_else(|| Fault::failed("the second session was not launched"))
}

/// Type `keys`, wait for the terminal to say how the action ended, keep the
/// screen and turn that into the step's result.
async fn act(
    case: &mut Case,
    keys: &str,
    success: &str,
    methods: &[&str],
    failures: &[&str],
    shot: &str,
    detail: &str,
) -> Result<String, Fault> {
    case.keys(keys).await?;
    let seen = case.await_seen(success, methods, failures).await?;
    case.shot(shot).await?;
    seen.into_result(detail)
}

async fn setup(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let first = launch(&mut case.client, &case.daemon.work, ALPHA).await?;
    state.alpha = Some(first);
    let second = launch(&mut case.client, &case.daemon.work, BETA).await?;
    state.beta = Some(second);
    state.alpha_label = ALPHA.to_string();
    wait_completed(&mut case.client, first).await?;
    wait_completed(&mut case.client, second).await?;
    case.wait_for(ALPHA).await?;
    case.wait_for(BETA).await?;
    case.shot("two-rows").await?;
    Ok("two sessions are Completed on the daemon and in the terminal's list".to_string())
}

/// `F2`, replace the title, Enter. The overlay sends `UpdateSessionTitle` and
/// changes the title on the terminal only when the daemon accepted it: the
/// notice is `Title updated`; a refusal shows `Rename failed: <the daemon's
/// line>` (the one line for an unserved method) and the row keeps its old
/// title. The daemon is read after a success. When the method is not served
/// the step is `Unserved(UpdateSessionTitle)` and the step
/// `rename-keeps-old-title` checks that the terminal did not show the new
/// title (crates/rsi/src/app/session_actions.rs, `rename_session_by_id`).
async fn rename(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let id = alpha(state)?;
    case.to_main().await?;
    select_row(&case.term, ALPHA).await?;
    case.key(Key::F(2)).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    case.key(Key::End).await?;
    for _ in 0..60 {
        case.key(Key::Backspace).await?;
    }
    case.keys(TITLE).await?;
    case.shot("rename-overlay").await?;
    case.key(Key::Enter).await?;
    let seen = case
        .await_seen("Title updated", &["UpdateSessionTitle"], &["Rename failed"])
        .await?;
    case.shot("renamed").await?;
    if let Seen::Unserved(..) = &seen {
        let screen = case.term.screen().await.text();
        match screen.contains(ALPHA) && !screen.contains(TITLE) {
            true => case.steps.passed(
                "rename-keeps-old-title",
                "after the refusal the list still shows the old title",
            ),
            false => case.steps.failed(
                "rename-keeps-old-title",
                format!(
                    "after the refusal the terminal did not keep the old title; screen:\n{screen}"
                ),
            ),
        }
    }
    seen.into_result("the terminal says the title is updated")?;
    let detail = daemon_holds(
        &mut case.client,
        id,
        Place::Live,
        "the new title",
        |found| found.is_some_and(|row| row.title.as_deref() == Some(TITLE)),
    )
    .await?;
    state.alpha_label = TITLE.to_string();
    Ok(detail)
}

async fn pin(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = beta(state)?;
    case.to_main().await?;
    select_row(&case.term, BETA).await?;
    act(
        case,
        "P",
        "Session pinned",
        &["TogglePin"],
        &["Pin failed"],
        "pinned",
        "the terminal says the session is pinned",
    )
    .await?;
    daemon_holds(
        &mut case.client,
        id,
        Place::Live,
        "pinned_at is set",
        |found| found.is_some_and(|row| row.pinned_at.is_some()),
    )
    .await
}

async fn unpin(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = beta(state)?;
    case.to_main().await?;
    select_row(&case.term, BETA).await?;
    act(
        case,
        "P",
        "Session unpinned",
        &["TogglePin"],
        &["Pin failed"],
        "unpinned",
        "the terminal says the session is unpinned",
    )
    .await?;
    daemon_holds(
        &mut case.client,
        id,
        Place::Live,
        "pinned_at is clear",
        |found| found.is_some_and(|row| row.pinned_at.is_none()),
    )
    .await
}

/// `<Space>a` on a Completed row archives at once.
async fn archive(case: &mut Case, state: &State) -> Result<String, Fault> {
    alpha(state)?;
    case.to_main().await?;
    select_row(&case.term, &state.alpha_label).await?;
    act(
        case,
        " a",
        &format!("Archived: {ALPHA}"),
        &["ArchiveSession"],
        &["Archive failed", "Archive attempt retained"],
        "archived",
        "the terminal says the session is archived",
    )
    .await
}

/// The daemon lists the archived session (it is read with the harness client).
async fn archive_listed(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = alpha(state)?;
    daemon_holds(
        &mut case.client,
        id,
        Place::Archived,
        "the archived list holds it",
        |found| found.is_some(),
    )
    .await
}

/// `ga` opens the archive zone, which lists the session.
async fn archive_zone(case: &mut Case, state: &State) -> Result<String, Fault> {
    case.to_main().await?;
    case.keys("ga").await?;
    case.wait_for("All projects / Archive").await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let screen = case.shot("archive-zone").await?;
    if unserved_in_screen(&screen)
        .iter()
        .any(|method| method == "ListArchivedSessions")
    {
        return Err(Fault::Unserved(
            vec!["ListArchivedSessions".to_string()],
            "the terminal showed its one line for it".to_string(),
        ));
    }
    if screen.contains("Failed to load archives") {
        return Err(Fault::failed(
            "the terminal says it failed to load the archive",
        ));
    }
    if !screen.contains(&state.alpha_label) {
        return Err(Fault::failed(format!(
            "the archive zone does not list {:?}",
            state.alpha_label
        )));
    }
    Ok("the archive zone lists the archived session".to_string())
}

/// `U` in the archive zone restores the focused session; `gs` returns.
async fn unarchive(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = alpha(state)?;
    act(
        case,
        "U",
        &format!("Unarchived: {ALPHA}"),
        &["UnarchiveSession"],
        &["Unarchive failed", "No archived session focused"],
        "unarchived",
        "the terminal says the session is unarchived",
    )
    .await?;
    let detail = daemon_holds(
        &mut case.client,
        id,
        Place::Live,
        "the session is Completed again",
        |found| found.is_some_and(|row| row.status == SessionStatus::Completed),
    )
    .await?;
    case.keys("gs").await?;
    visible(&case.term, MAIN_MARKER).await?;
    Ok(detail)
}

/// A Running session cannot be archived at once: `<Space>a` marks it to be
/// archived when its turn ends, and the daemon holds the mark.
async fn mark_pending_archive(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let id = launch(&mut case.client, &case.daemon.work, HELD_QUERY).await?;
    state.held = Some(id);
    daemon_holds(
        &mut case.client,
        id,
        Place::Live,
        "the turn is in flight",
        |found| found.is_some_and(|row| row.status == SessionStatus::Running),
    )
    .await?;
    case.to_main().await?;
    case.wait_for(HELD_LABEL).await?;
    select_row(&case.term, HELD_LABEL).await?;
    act(
        case,
        " a",
        "Will archive when complete",
        &["MarkPendingArchive"],
        &["Mark pending archive failed"],
        "pending-archive",
        "the terminal says the session will be archived when it completes",
    )
    .await?;
    daemon_holds(
        &mut case.client,
        id,
        Place::Live,
        "pending_archive is set",
        |found| found.is_some_and(|row| row.pending_archive),
    )
    .await
}

/// After a successful mark, the daemon archives the session at completion.
async fn pending_archive_settles(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = state
        .held
        .ok_or_else(|| Fault::failed("the held session was not launched"))?;
    daemon_holds(
        &mut case.client,
        id,
        Place::Archived,
        "the archived list holds the session",
        |found| found.is_some(),
    )
    .await
}

/// A refused mark must not change the session, even when the archive is readable.
async fn refused_archive_stays_live(case: &mut Case, id: uuid::Uuid) -> Result<String, Fault> {
    daemon_holds(
        &mut case.client,
        id,
        Place::Live,
        "the unmarked session completed in the live list",
        |found| {
            found.is_some_and(|row| row.status == SessionStatus::Completed && !row.pending_archive)
        },
    )
    .await?;
    if find_session(&mut case.client, id, Place::Archived)
        .await?
        .is_some()
    {
        return Err(Fault::failed(
            "the archive contains the session despite the refused mark",
        ));
    }
    Ok("the session completed without a pending mark and is absent from the archive".to_string())
}

/// `DD` deletes the focused session: it moves to the trash.
async fn delete(case: &mut Case, state: &State) -> Result<String, Fault> {
    beta(state)?;
    case.to_main().await?;
    select_row(&case.term, BETA).await?;
    act(
        case,
        "DD",
        &format!("Deleted: {BETA}"),
        &["DeleteSession"],
        &["Delete failed", "Cannot delete"],
        "deleted",
        "the terminal says the session is deleted",
    )
    .await
}

async fn delete_listed(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = beta(state)?;
    daemon_holds(
        &mut case.client,
        id,
        Place::Trash,
        "the trash holds it",
        |found| found.is_some(),
    )
    .await
}

/// `<Space>gX` lists the deleted session in time groups.
async fn trash_browser(case: &mut Case) -> Result<String, Fault> {
    case.to_main().await?;
    act(
        case,
        " gX",
        "Past Day",
        &["ListDeletedSessions"],
        &["Failed to load trash"],
        "trash-browser",
        "the trash browser lists the deleted session",
    )
    .await
}

/// `U` in the trash browser restores the session.
async fn undelete(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = beta(state)?;
    act(
        case,
        "U",
        "Restored",
        &["UndeleteSession"],
        &["Restore failed"],
        "restored",
        "the terminal says the session is restored",
    )
    .await?;
    daemon_holds(
        &mut case.client,
        id,
        Place::Live,
        "the session is Completed again",
        |found| found.is_some_and(|row| row.status == SessionStatus::Completed),
    )
    .await
}

/// `D` in the trash browser purges. The seed does not serve `PurgeSession`:
/// the step passes on the terminal's one line and on the session staying in
/// the trash. A daemon that does serve it passes too, with the session gone.
async fn purge(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = beta(state)?;
    case.to_main().await?;
    select_row(&case.term, BETA).await?;
    act(
        case,
        "DD",
        &format!("Deleted: {BETA}"),
        &["DeleteSession"],
        &["Delete failed", "Cannot delete"],
        "deleted-again",
        "deleted again",
    )
    .await?;
    case.to_main().await?;
    act(
        case,
        " gX",
        "Past Day",
        &["ListDeletedSessions"],
        &["Failed to load trash"],
        "trash-again",
        "the trash lists it again",
    )
    .await?;
    case.keys("D").await?;
    let seen = case
        .await_seen("Purged", &["PurgeSession"], &["Purge failed"])
        .await?;
    case.shot("purge").await?;
    let result = match seen {
        Seen::Unserved(method, line) if method == "PurgeSession" => {
            if !line.contains(PURGE_LINE) {
                return Err(Fault::failed(format!(
                    "the one line is {line:?}, not {PURGE_LINE:?}"
                )));
            }
            daemon_holds(
                &mut case.client,
                id,
                Place::Trash,
                "the session is still in the trash",
                |found| found.is_some(),
            )
            .await
            .map(|held| format!("the terminal shows the one line for PurgeSession; {held}"))
        }
        Seen::Success => daemon_holds(
            &mut case.client,
            id,
            Place::Trash,
            "the session is gone from the trash",
            |found| found.is_none(),
        )
        .await
        .map(|held| format!("PurgeSession is served here; {held}")),
        other => other.into_result(""),
    };
    case.to_main().await?;
    result
}

/// `<Space>gq` with no session asking: the terminal says so.
async fn question_modal_empty(case: &mut Case) -> Result<String, Fault> {
    case.to_main().await?;
    case.keys(" gq").await?;
    case.wait_for("No sessions waiting for input").await?;
    case.shot("question-modal-empty").await?;
    Ok("with nothing pending the terminal says no session is waiting for input".to_string())
}

async fn walk(case: &mut Case) -> E2eResult<()> {
    let mut state = State::default();
    let result = setup(case, &mut state).await;
    case.steps.record("setup-sessions", result);
    if case
        .steps
        .skip_unless_passed("rename-session", "setup-sessions")
    {
        return Ok(());
    }
    let result = rename(case, &mut state).await;
    case.steps.record("rename-session", result);

    let result = pin(case, &state).await;
    case.steps.record("pin-session", result);
    if !case
        .steps
        .skip_unless_passed("unpin-session", "pin-session")
    {
        let result = unpin(case, &state).await;
        case.steps.record("unpin-session", result);
    }

    let result = archive(case, &state).await;
    case.steps.record("archive-session", result);
    if !case
        .steps
        .skip_unless_passed("archive-listed-by-daemon", "archive-session")
    {
        let result = archive_listed(case, &state).await;
        case.steps.record("archive-listed-by-daemon", result);
        let result = archive_zone(case, &state).await;
        case.steps.record("archive-zone-lists", result);
        if !case
            .steps
            .skip_unless_passed("unarchive-session", "archive-zone-lists")
        {
            let result = unarchive(case, &state).await;
            case.steps.record("unarchive-session", result);
        }
        case.to_main().await?;
    }

    let result = mark_pending_archive(case, &mut state).await;
    let refused = matches!(&result, Err(Fault::Unserved(..)));
    case.steps.record("mark-pending-archive", result);
    fs::write(case.release_file(), "")?;
    if !case
        .steps
        .skip_unless_passed("pending-archive-settles", "mark-pending-archive")
    {
        let result = pending_archive_settles(case, &state).await;
        case.steps.record("pending-archive-settles", result);
    } else if refused && let Some(id) = state.held {
        let result = refused_archive_stays_live(case, id).await;
        case.steps.record("refused-archive-stays-live", result);
    }

    let result = delete(case, &state).await;
    case.steps.record("delete-session", result);
    if !case
        .steps
        .skip_unless_passed("delete-listed-by-daemon", "delete-session")
    {
        let result = delete_listed(case, &state).await;
        case.steps.record("delete-listed-by-daemon", result);
        let result = trash_browser(case).await;
        case.steps.record("trash-browser-lists", result);
        if !case
            .steps
            .skip_unless_passed("undelete-session", "trash-browser-lists")
        {
            let result = undelete(case, &state).await;
            case.steps.record("undelete-session", result);
        }
        case.to_main().await?;
        if !case
            .steps
            .skip_unless_passed("purge-shows-the-one-line", "undelete-session")
        {
            let result = purge(case, &state).await;
            case.steps.record("purge-shows-the-one-line", result);
        }
    }

    let result = question_modal_empty(case).await;
    case.steps.record("answer-question-modal-empty", result);
    case.steps.blocked(
        "answer-question-send",
        "needs a stand-in provider that emits a question (a session with a pending question): the stand-in FAKE_CLAUDE cannot ask one and is not changed. The terminal sends AnswerQuestion {session_id, response_text} fire-and-forget, so a refusal is not on screen; it is in the terminal's log as `Fire-and-forget RPC error`",
    );
    Ok(())
}

fn walk_boxed(case: &mut Case) -> Pin<Box<dyn Future<Output = E2eResult<()>> + '_>> {
    Box::pin(walk(case))
}

#[tokio::test]
async fn test_e2e_family_session_edits() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let walk: Walk = walk_boxed;
    run_family_case("session-edits", FAMILY, walk).await
}
