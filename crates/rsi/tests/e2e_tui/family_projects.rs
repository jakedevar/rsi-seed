//! #1380 STEP 8, family case C2: projects (hub #9528).
//!
//! Methods: `CreateProject`, `UpdateProject`, `DeleteProject`, `ListProjects`,
//! `UpdateSessionProject`, `ResolveSessionIdPrefix`. The case does what an
//! operator does and then reads the daemon:
//!
//! - creates a project in the project form (name, path, colour), edits it in
//!   the same form, deletes it from the picker (rows only: the project's
//!   directory and the session stay);
//! - moves a session into the project with `<Space>C` (`UpdateSessionProject`);
//! - opens a session by id prefix with `:goto` (`ResolveSessionIdPrefix`), a
//!   known prefix and an unknown one;
//! - opens the three screens that need a project, in the project's workspace:
//!   the file finder, the Issues workspace and `:intake`, none of which may
//!   say "no project". The Issues workspace and intake ask for methods of
//!   other families (#9532, the Intake feature); a refusal of those is a note,
//!   not a miss of this family.
//!
//! The reference is the old daemon at 54767c1d6148 (TERMINAL-LANE.md, "STEP
//! 8"). Gated like every other case (`RSI_E2E=1`); compiled and never run by
//! the terminal lane.
use super::family_support::{
    Case, Fault, Place, Seen, Walk, daemon_holds, find_session, launch, run_family_case,
    select_row, unserved_in_screen, wait_completed,
};
use super::first_daemon::NOT_SERVED;
use super::*;
use rsi_common::types::Project;
use std::future::Future;
use std::pin::Pin;
use std::result::Result;

/// The methods of this family.
const FAMILY: &[&str] = &[
    "CreateProject",
    "UpdateProject",
    "DeleteProject",
    "ListProjects",
    "UpdateSessionProject",
    "ResolveSessionIdPrefix",
];
const PROJECT_NAME: &str = "family project";
const RENAMED: &str = "family project two";
/// The second entry of the form's colour palette (`PROJECT_COLORS` in
/// crates/rsi/src/overlay/project_form.rs): one Right on the colour field.
const GREEN: &str = "#a6e3a1";
const SESSION_QUERY: &str = "project case row";
/// What the open transcript shows of the session's one turn: the stand-in
/// writes back the prompt it was given (`done (call 1): <prompt>`).
const TRANSCRIPT_LINE: &str = "done (call 1): project case row";
/// What a screen that needs a project says without one.
const NO_PROJECT: [&str; 3] = [
    "No project selected",
    "NO PROJECT SELECTED",
    "Select a project first",
];
/// Time for a key's effect to reach the screen before it is read.
const SETTLE: Duration = Duration::from_millis(1200);

#[derive(Default)]
struct State {
    session: Option<uuid::Uuid>,
    project: Option<Project>,
    /// The project's name as the daemon now holds it.
    name: String,
}

/// Open the project picker (`<Space>p`) and wait for it.
async fn open_picker(case: &mut Case) -> Result<(), Fault> {
    case.to_main().await?;
    case.keys(" p").await?;
    case.wait_for("Workspaces").await?;
    Ok(())
}

async fn setup_session(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let id = launch(&mut case.client, &case.daemon.work, SESSION_QUERY).await?;
    state.session = Some(id);
    wait_completed(&mut case.client, id).await?;
    case.wait_for(SESSION_QUERY).await?;
    case.shot("session-row").await?;
    Ok("a session is on the daemon and in the terminal's list".to_string())
}

/// Fill the form with the name, the committed tree as the path and the
/// second colour, and save it.
async fn create_project_inner(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let repo = case.daemon.prepare_project()?;
    open_picker(case).await?;
    case.key(Key::Ctrl('n')).await?;
    case.wait_for(" New Project ").await?;
    case.keys(PROJECT_NAME).await?;
    case.key(Key::Tab).await?;
    let path = repo.display().to_string();
    case.keys(&path).await?;
    case.key(Key::Tab).await?;
    case.key(Key::Right).await?;
    case.wait_for("Green").await?;
    case.shot("project-form-filled").await?;
    case.key(Key::Enter).await?;
    let saved = format!("Saved project: {PROJECT_NAME}");
    let seen = case
        .await_seen(
            &saved,
            &["CreateProject"],
            &["Save failed", "Project name required"],
        )
        .await?;
    if !matches!(seen, Seen::Success) {
        return seen.into_result("");
    }
    case.shot("project-created").await?;
    let projects = case.client.list_projects().await?;
    let project = projects
        .into_iter()
        .find(|project| project.name == PROJECT_NAME)
        .ok_or_else(|| Fault::failed("ListProjects does not list the project the form saved"))?;
    if project.path.as_deref() != Some(repo.as_path()) {
        return Err(Fault::failed(format!(
            "the daemon holds the path {:?}, the form sent {path:?}",
            project.path
        )));
    }
    if project.color != GREEN {
        return Err(Fault::failed(format!(
            "the daemon holds the colour {:?}, the form's second colour is {GREEN}",
            project.color
        )));
    }
    state.name = PROJECT_NAME.to_string();
    state.project = Some(project);
    Ok("the daemon lists the project with the form's name, path and colour".to_string())
}

async fn create_project(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let result = create_project_inner(case, state).await;
    case.to_main().await?;
    result
}

/// Edit the project in the same form: the name field is focused and holds the
/// old name; it is replaced.
async fn update_project_inner(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    open_picker(case).await?;
    case.keys(&state.name).await?;
    case.key(Key::Ctrl('e')).await?;
    case.wait_for(" Edit Project ").await?;
    case.key(Key::End).await?;
    for _ in 0..state.name.chars().count() {
        case.key(Key::Backspace).await?;
    }
    case.keys(RENAMED).await?;
    case.wait_for(RENAMED).await?;
    case.shot("project-form-edited").await?;
    case.key(Key::Enter).await?;
    let saved = format!("Saved project: {RENAMED}");
    let seen = case
        .await_seen(
            &saved,
            &["UpdateProject"],
            &["Save failed", "Project name required"],
        )
        .await?;
    if !matches!(seen, Seen::Success) {
        return seen.into_result("");
    }
    let id = state.project.as_ref().map(|project| project.id);
    let projects = case.client.list_projects().await?;
    let held = projects
        .iter()
        .find(|project| Some(project.id) == id)
        .ok_or_else(|| Fault::failed("ListProjects lost the project after the edit"))?;
    if held.name != RENAMED {
        return Err(Fault::failed(format!(
            "the daemon holds the name {:?} after the edit, the form saved {RENAMED:?}",
            held.name
        )));
    }
    state.name = RENAMED.to_string();
    Ok("the daemon holds the new name under the same id".to_string())
}

async fn update_project(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let result = update_project_inner(case, state).await;
    case.to_main().await?;
    result
}

/// `<Space>C` on the session row, then the project by its name.
async fn move_session_inner(case: &mut Case, state: &State) -> Result<String, Fault> {
    let session = state
        .session
        .ok_or_else(|| Fault::failed("no session was launched"))?;
    let project = state
        .project
        .as_ref()
        .ok_or_else(|| Fault::failed("no project was created"))?;
    case.to_main().await?;
    select_row(&case.term, SESSION_QUERY).await?;
    case.keys(" C").await?;
    case.wait_for(&state.name).await?;
    case.keys(&state.name).await?;
    case.shot("reassign-picker").await?;
    case.key(Key::Enter).await?;
    let moved = format!("Session \u{2192} {}", state.name);
    let seen = case
        .await_seen(&moved, &["UpdateSessionProject"], &["Reassign failed"])
        .await?;
    if !matches!(seen, Seen::Success) {
        return seen.into_result("");
    }
    let wanted = Some(project.id);
    daemon_holds(
        &mut case.client,
        session,
        Place::Live,
        "the session's project is the new project",
        |found| found.is_some_and(|row| row.project_id == wanted),
    )
    .await
}

async fn move_session(case: &mut Case, state: &State) -> Result<String, Fault> {
    let result = move_session_inner(case, state).await;
    case.to_main().await?;
    result
}

/// `:goto` with the first eight characters of the session's id.
async fn goto_known_prefix(case: &mut Case, state: &State) -> Result<String, Fault> {
    let session = state
        .session
        .ok_or_else(|| Fault::failed("no session was launched"))?;
    let prefix: String = session.to_string().chars().take(8).collect();
    case.to_main().await?;
    case.command(&format!("goto {prefix}")).await?;
    let seen = case
        .await_seen(
            // The list preview already contains TRANSCRIPT_LINE. Only
            // the opened detail shows the stand-in's first message too.
            "PONG from the stand-in provider",
            &["ResolveSessionIdPrefix"],
            &[
                "Could not look up session",
                "Unknown session",
                "Not a session id",
                "is too short",
            ],
        )
        .await?;
    if matches!(seen, Seen::Success) {
        let transcript = case.wait_for(TRANSCRIPT_LINE).await?;
        if !transcript.contains("PONG from the stand-in provider") {
            return Err(Fault::failed(
                "the opened transcript did not show both messages",
            ));
        }
    }
    case.shot("goto-known").await?;
    let result = seen.into_result("the prefix resolved and the session's transcript opened");
    case.to_main().await?;
    result
}

/// A prefix no session has: the terminal says so in its own words.
async fn goto_unknown_prefix(case: &mut Case) -> Result<String, Fault> {
    case.to_main().await?;
    case.command("goto ffffffff").await?;
    let seen = case
        .await_seen(
            "Unknown session: no session id starts with ffffffff",
            &["ResolveSessionIdPrefix"],
            &["Could not look up session"],
        )
        .await?;
    case.shot("goto-unknown").await?;
    seen.into_result("an unknown prefix is reported as unknown, not as an error")
}

/// Open the project's workspace tab from the picker.
async fn open_workspace(case: &mut Case, state: &State) -> Result<String, Fault> {
    open_picker(case).await?;
    case.keys(&state.name).await?;
    case.key(Key::Enter).await?;
    tokio::time::sleep(SETTLE).await;
    let screen = case.shot("workspace").await?;
    if !screen.contains(&format!("{} / Sessions", state.name)) {
        return Err(Fault::failed(format!(
            "the project's workspace does not show its name {:?}",
            state.name
        )));
    }
    Ok("the project's workspace opened".to_string())
}

/// The screen says nothing of a missing project.
fn names_no_project(screen: &str) -> Option<&'static str> {
    NO_PROJECT.into_iter().find(|text| screen.contains(text))
}

/// The file finder opens on the project's directory.
async fn file_finder(case: &mut Case) -> Result<String, Fault> {
    let _ = select_row(&case.term, SESSION_QUERY).await;
    case.keys("  ").await?;
    tokio::time::sleep(SETTLE).await;
    let screen = case.shot("file-finder").await?;
    let result = match names_no_project(&screen) {
        Some(text) => Err(Fault::failed(format!("the file finder says {text:?}"))),
        None if screen.contains("Find File") => Ok("the file finder opened".to_string()),
        None => Err(Fault::failed("the file finder did not open")),
    };
    case.escape().await?;
    result
}

async fn issues_workspace(case: &mut Case) -> Result<String, Fault> {
    case.keys(" i").await?;
    tokio::time::sleep(SETTLE).await;
    let screen = case.shot("issues-workspace").await?;
    let unserved = unserved_in_screen(&screen);
    let result = match names_no_project(&screen) {
        Some(text) => Err(Fault::failed(format!("the Issues workspace says {text:?}"))),
        None if screen.contains("Issues unavailable") => {
            Err(Fault::failed("the Issues workspace says it is unavailable"))
        }
        None => Ok(format!(
            "the Issues workspace opened for the project; methods of other families it asked for and the daemon does not serve: {}",
            if unserved.is_empty() {
                "none".to_string()
            } else {
                unserved.join(", ")
            }
        )),
    };
    case.escape().await?;
    result
}

async fn intake(case: &mut Case) -> Result<String, Fault> {
    case.command("intake file a request").await?;
    if case.listed("LaunchIntakeSession") == Some(false) {
        case.wait_for(NOT_SERVED).await?;
        let screen = case.shot("intake-hidden").await?;
        if names_no_project(&screen).is_some() || !screen.contains(NOT_SERVED) {
            return Err(Fault::failed(
                "expected the hidden intake notice in the project",
            ));
        }
        return Ok("the palette refused intake for the unlisted LaunchIntakeSession".to_string());
    }
    let seen = case
        .await_seen(
            "Intake agent is filing your request",
            &["LaunchIntakeSession"],
            &["Select a project first", "Unknown command", "Intake failed"],
        )
        .await?;
    case.shot("intake").await?;
    match seen {
        Seen::Success => Ok("intake started for the project".to_string()),
        Seen::Unserved(method, _) => Ok(format!(
            "intake asked the daemon for {method}, which it does not serve; the screen did not say no project"
        )),
        Seen::Failure(line) => Err(Fault::failed(format!("the terminal showed: {line}"))),
    }
}

/// Delete from the picker with Ctrl+D: rows only. The daemon no longer lists
/// the project; the session is still there.
async fn delete_project_inner(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = state.project.as_ref().map(|project| project.id);
    open_picker(case).await?;
    case.keys(&state.name).await?;
    case.key(Key::Ctrl('d')).await?;
    let deleted = format!("Deleted project: {}", state.name);
    let seen = case
        .await_seen(&deleted, &["DeleteProject"], &["Delete project failed"])
        .await?;
    case.shot("project-deleted").await?;
    if !matches!(seen, Seen::Success) {
        return seen.into_result("");
    }
    let projects = case.client.list_projects().await?;
    if projects.iter().any(|project| Some(project.id) == id) {
        return Err(Fault::failed(
            "ListProjects still lists the deleted project",
        ));
    }
    let session = state
        .session
        .ok_or_else(|| Fault::failed("no session was launched"))?;
    if find_session(&mut case.client, session, Place::Live)
        .await?
        .is_none()
    {
        return Err(Fault::failed(
            "deleting the project removed the session row",
        ));
    }
    Ok("the project is gone from ListProjects and the session row stayed".to_string())
}

async fn delete_project(case: &mut Case, state: &State) -> Result<String, Fault> {
    let result = delete_project_inner(case, state).await;
    case.to_main().await?;
    result
}

async fn walk(case: &mut Case) -> E2eResult<()> {
    let mut state = State::default();
    let result = setup_session(case, &mut state).await;
    case.steps.record("setup-session", result);
    if case
        .steps
        .skip_unless_passed("create-project-form", "setup-session")
    {
        return Ok(());
    }
    let result = create_project(case, &mut state).await;
    case.steps.record("create-project-form", result);
    if !case
        .steps
        .skip_unless_passed("update-project-form", "create-project-form")
    {
        let result = update_project(case, &mut state).await;
        case.steps.record("update-project-form", result);
    }
    if !case
        .steps
        .skip_unless_passed("move-session-into-project", "create-project-form")
    {
        let result = move_session(case, &state).await;
        case.steps.record("move-session-into-project", result);
    }
    let result = goto_known_prefix(case, &state).await;
    case.steps.record("goto-known-prefix", result);
    let result = goto_unknown_prefix(case).await;
    case.steps.record("goto-unknown-prefix", result);
    if !case
        .steps
        .skip_unless_passed("open-project-workspace", "create-project-form")
    {
        let result = open_workspace(case, &state).await;
        case.steps.record("open-project-workspace", result);
        let moved = !case
            .steps
            .skip_unless_passed("screen-file-finder", "move-session-into-project");
        if moved {
            let result = file_finder(case).await;
            case.steps.record("screen-file-finder", result);
        }
        if !case
            .steps
            .skip_unless_passed("screen-issues-workspace", "open-project-workspace")
        {
            let result = issues_workspace(case).await;
            case.steps.record("screen-issues-workspace", result);
            let result = intake(case).await;
            case.steps.record("screen-intake", result);
        }
        if let Err(fault) = case.leave_project(&state.name).await {
            case.steps.failed("leave-workspace", format!("{fault:?}"));
        }
    }
    if !case
        .steps
        .skip_unless_passed("delete-project-picker", "create-project-form")
    {
        let result = delete_project(case, &state).await;
        case.steps.record("delete-project-picker", result);
    }
    Ok(())
}

fn walk_boxed(case: &mut Case) -> Pin<Box<dyn Future<Output = E2eResult<()>> + '_>> {
    Box::pin(walk(case))
}

#[tokio::test]
async fn test_e2e_family_projects() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let walk: Walk = walk_boxed;
    run_family_case("projects", FAMILY, walk).await
}
