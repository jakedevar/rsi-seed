//! `]a` and `[a`, key by key with the screen drawn after each: a target the
//! list shows is selected, and a target it does not show is opened in the
//! pane. The targets are the sessions whose own state needs the operator.

use crate::app::App;
use crate::app::attention::attention_session_ids;
use crate::types::{Pane, SessionListZone};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use rsi_common::types::{Session, SessionKind, SessionStatus};
use uuid::Uuid;

/// A session named `title`.
fn session(title: &str, kind: SessionKind, status: SessionStatus) -> Session {
    let mut session = crate::app::app_test_helpers::baseline_session(Uuid::new_v4(), kind);
    session.title = Some(title.to_string());
    session.status = status;
    session
}

/// The title and the id of each of `sessions`.
fn titles_of(sessions: &[&Session]) -> Vec<(String, Uuid)> {
    sessions
        .iter()
        .map(|session| (session.title.clone().expect("a title"), session.id))
        .collect()
}

/// An app that has loaded `sessions` in this order, with the list drawn for
/// `project` when one is given.
fn app_with(sessions: Vec<Session>, project: Option<Uuid>) -> App {
    let mut app = crate::app::app_test_helpers::with_session_list(0);
    app.current_project_id = project;
    app.active_tab_mut().project_id = project;
    let order: Vec<Uuid> = sessions.iter().map(|session| session.id).collect();
    app.update_sessions(sessions);
    app.session_order = order;
    app.recalculate_filtered_order();
    app
}

/// Put the list's selection on the row of `id`.
fn select_row(app: &mut App, id: Uuid) {
    let row = app
        .filtered_session_order
        .iter()
        .position(|shown| *shown == id)
        .expect("the session has a row");
    let focused = app.active_tab().focused_pane;
    let pane = app
        .active_tab_mut()
        .layout
        .find_pane_mut(focused)
        .expect("the focused pane");
    *pane = Pane::SessionList {
        selected_index: row,
        selected_session: Some(id),
        scroll_offset: 0,
        active_zone: Default::default(),
        archive_selected_index: 0,
        jobs_selected_index: 0,
    };
}

/// The whole screen at 100x30 after one full draw, one string per row.
fn screen(app: &mut App) -> Vec<String> {
    let (width, height) = (100u16, 30u16);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

/// What the operator sees after a key.
#[derive(Debug, PartialEq)]
enum Shown {
    /// The list, with the selection mark on the row of the session of this
    /// title.
    Row(String),
    /// The session of this title, opened in the pane.
    Opened(String),
}

fn row(title: &str) -> Shown {
    Shown::Row(title.to_string())
}

fn opened(title: &str) -> Shown {
    Shown::Opened(title.to_string())
}

/// Draws the screen and reads from it what the focused pane shows: the title
/// on the row that carries the selection mark, which is also the session the
/// selection names, or the title of the session the pane has opened.
fn shown(app: &mut App, titles: &[(String, Uuid)]) -> Shown {
    let rows = screen(app);
    let dump = rows.join("\n");
    let focused = app.active_tab().focused_pane;
    let pane = app
        .active_tab()
        .layout
        .find_pane(focused)
        .expect("the focused pane")
        .clone();
    match pane {
        Pane::SessionDetail { session_id } => {
            let (title, _) = titles
                .iter()
                .find(|(_, id)| *id == session_id)
                .unwrap_or_else(|| panic!("the opened session {session_id} is one of the test's"));
            assert!(
                rows.iter().any(|row| row.contains(title.as_str())),
                "the title of the opened session, {title}, is on the screen:\n{dump}"
            );
            Shown::Opened(title.clone())
        }
        Pane::SessionList {
            selected_session, ..
        } => {
            let (title, id) = rows
                .iter()
                .filter(|row| row.contains('▌'))
                .find_map(|row| {
                    titles
                        .iter()
                        .find(|(title, _)| row.contains(title.as_str()))
                })
                .unwrap_or_else(|| panic!("a marked row names a session:\n{dump}"));
            assert_eq!(
                selected_session,
                Some(*id),
                "the selection names the session of the marked row, {title}:\n{dump}"
            );
            Shown::Row(title.clone())
        }
        _ => panic!("the pane is the list or a session:\n{dump}"),
    }
}

/// Press each key of `keys`, then say what the screen shows.
async fn press(app: &mut App, keys: &str, titles: &[(String, Uuid)]) -> Shown {
    for key in keys.chars() {
        crate::event::step_once(app, KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)).await;
    }
    shown(app, titles)
}

/// From the row of `runs-quietly`: `]a` three times, then `[a` three times,
/// over the three sessions that need the operator, of which `asks-middle` has
/// no row in the list.
async fn assert_the_keys_open_the_middle_one_and_go_round(
    app: &mut App,
    titles: &[(String, Uuid)],
) {
    assert_eq!(shown(app, titles), row("runs-quietly"));
    assert_eq!(press(app, "]a", titles).await, row("asks-first"));
    assert_eq!(
        press(app, "]a", titles).await,
        opened("asks-middle"),
        "a session the list does not show is opened, and no row is left selected for it"
    );
    assert_eq!(
        press(app, "]a", titles).await,
        opened("asks-last"),
        "from a session's own view the key opens the next one, as before"
    );
    assert_eq!(press(app, "[a", titles).await, opened("asks-middle"));
    assert_eq!(press(app, "[a", titles).await, opened("asks-first"));
    assert_eq!(
        press(app, "[a", titles).await,
        opened("asks-last"),
        "before the first one comes the last"
    );
}

#[tokio::test]
async fn the_attention_keys_open_a_child_of_a_collapsed_container_and_go_round_both_ways() {
    use SessionKind::{Epic, Standard};
    let quiet = session("runs-quietly", Standard, SessionStatus::Running);
    let first = session("asks-first", Standard, SessionStatus::WaitingApproval);
    let epic = session("the-epic", Epic, SessionStatus::Running);
    let mut middle = session("asks-middle", Standard, SessionStatus::WaitingApproval);
    middle.parent_id = Some(epic.id);
    let last = session("asks-last", Standard, SessionStatus::WaitingApproval);
    let titles = titles_of(&[&quiet, &first, &epic, &middle, &last]);
    let (quiet_id, first_id, middle_id, last_id) = (quiet.id, first.id, middle.id, last.id);
    let mut app = app_with(vec![quiet, first, epic, middle, last], None);
    select_row(&mut app, quiet_id);

    assert_eq!(
        attention_session_ids(&app),
        [first_id, middle_id, last_id],
        "three sessions need the operator, the child of the epic among them"
    );
    assert!(
        !app.filtered_session_order.contains(&middle_id),
        "the child of the collapsed epic has no row"
    );

    assert_the_keys_open_the_middle_one_and_go_round(&mut app, &titles).await;
}

#[tokio::test]
async fn the_attention_keys_open_a_session_of_another_project_and_go_round_both_ways() {
    use SessionKind::Standard;
    let (here, elsewhere) = (Uuid::new_v4(), Uuid::new_v4());
    let mut quiet = session("runs-quietly", Standard, SessionStatus::Running);
    let mut first = session("asks-first", Standard, SessionStatus::WaitingApproval);
    let mut middle = session("asks-middle", Standard, SessionStatus::WaitingApproval);
    let mut last = session("asks-last", Standard, SessionStatus::WaitingApproval);
    quiet.project_id = Some(here);
    first.project_id = Some(here);
    middle.project_id = Some(elsewhere);
    last.project_id = Some(here);
    let titles = titles_of(&[&quiet, &first, &middle, &last]);
    let (quiet_id, first_id, middle_id, last_id) = (quiet.id, first.id, middle.id, last.id);
    let mut app = app_with(vec![quiet, first, middle, last], Some(here));
    select_row(&mut app, quiet_id);

    assert_eq!(
        attention_session_ids(&app),
        [first_id, middle_id, last_id],
        "the attention list holds the session of the other project too"
    );
    assert!(
        !app.filtered_session_order.contains(&middle_id),
        "the list of this project has no row for it"
    );

    assert_the_keys_open_the_middle_one_and_go_round(&mut app, &titles).await;
}

/// Put the list in `zone`, with that zone's cursor on its first row, which is
/// the row of `id`.
fn put_the_cursor_in(app: &mut App, zone: SessionListZone, id: Uuid) {
    let focused = app.active_tab().focused_pane;
    let pane = app
        .active_tab_mut()
        .layout
        .find_pane_mut(focused)
        .expect("the focused pane");
    *pane = Pane::SessionList {
        selected_index: 0,
        selected_session: Some(id),
        scroll_offset: 0,
        active_zone: zone,
        archive_selected_index: 0,
        jobs_selected_index: 0,
    };
}

/// The zone the list's heading names, and the title on every screen row that
/// carries the selection mark.
fn zone_and_marked_rows(app: &mut App, titles: &[(String, Uuid)]) -> (String, Vec<String>) {
    let rows = screen(app);
    let dump = rows.join("\n");
    let zone = ["Sessions", "Jobs", "Archive"]
        .into_iter()
        .find(|zone| {
            rows.iter()
                .any(|row| row.contains(&format!("All projects / {zone}")))
        })
        .unwrap_or_else(|| panic!("the list's heading names its zone:\n{dump}"));
    let marked = rows
        .iter()
        .filter(|row| row.contains('▌'))
        .flat_map(|row| {
            titles
                .iter()
                .filter(|(title, _)| row.contains(title.as_str()))
                .map(|(title, _)| title.clone())
        })
        .collect();
    (zone.to_string(), marked)
}

fn zone_with_mark_on(zone: &str, title: &str) -> (String, Vec<String>) {
    (zone.to_string(), vec![title.to_string()])
}

/// Press Enter, then say what the screen shows.
async fn press_enter(app: &mut App, titles: &[(String, Uuid)]) -> Shown {
    crate::event::step_once(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await;
    shown(app, titles)
}

/// A session a scheduled job started, last changed `days_old` days ago: its
/// row is in the Jobs zone, newest first.
fn job_session(title: &str, status: SessionStatus, days_old: i64) -> Session {
    let mut job = session(title, SessionKind::Standard, status);
    job.scheduled_job_id = Some(Uuid::new_v4());
    job.updated_at = chrono::Utc::now() - chrono::Duration::days(days_old);
    job
}

#[tokio::test]
async fn from_the_jobs_and_the_archive_zone_the_attention_key_moves_the_cursor_to_the_main_row() {
    use SessionKind::Standard;
    for (zone, zone_name, cursor_on) in [
        (SessionListZone::Jobs, "Jobs", "nightly-job"),
        (SessionListZone::Archive, "Archive", "old-archived"),
    ] {
        let quiet = session("runs-quietly", Standard, SessionStatus::Running);
        let first = session("asks-first", Standard, SessionStatus::WaitingApproval);
        let last = session("asks-last", Standard, SessionStatus::WaitingApproval);
        let job = job_session("nightly-job", SessionStatus::Completed, 0);
        let archived = session("old-archived", Standard, SessionStatus::Archived);
        let titles = titles_of(&[&quiet, &first, &last, &job, &archived]);
        let (first_id, last_id) = (first.id, last.id);
        let (job_id, archived_id) = (job.id, archived.id);
        let mut app = app_with(vec![quiet, first, last, job], None);
        app.sessions
            .insert(archived_id, crate::types::SessionState::new(archived));
        app.filtered_archived_order = vec![archived_id];
        assert_eq!(app.filtered_jobs_order, [job_id], "{zone_name}");
        assert_eq!(
            attention_session_ids(&app),
            [first_id, last_id],
            "{zone_name}"
        );

        // The zone has the keys and its cursor is on its one row.
        let cursor_id = if zone == SessionListZone::Jobs {
            job_id
        } else {
            archived_id
        };
        put_the_cursor_in(&mut app, zone, cursor_id);
        assert_eq!(shown(&mut app, &titles), row(cursor_on), "{zone_name}");
        assert_eq!(
            zone_and_marked_rows(&mut app, &titles),
            zone_with_mark_on(zone_name, cursor_on),
            "{zone_name}: before the key"
        );

        // `]a` selects a session with a row in the main list: the list shows
        // the main zone, and the one mark on the screen is on that row.
        assert_eq!(press(&mut app, "]a", &titles).await, row("asks-first"));
        assert_eq!(
            zone_and_marked_rows(&mut app, &titles),
            zone_with_mark_on("Sessions", "asks-first"),
            "{zone_name}: after ]a"
        );

        // `j` moves from that row to the main row under it, and `k` back.
        let main_rows = app.filtered_session_order.clone();
        let place = main_rows
            .iter()
            .position(|id| *id == first_id)
            .expect("asks-first has a main row");
        let (under_it, _) = titles
            .iter()
            .find(|(_, id)| *id == main_rows[place + 1])
            .expect("the main row under asks-first is one of the test's");
        assert_eq!(press(&mut app, "j", &titles).await, row(under_it));
        assert_eq!(
            zone_and_marked_rows(&mut app, &titles),
            zone_with_mark_on("Sessions", under_it),
            "{zone_name}: after j"
        );
        assert_eq!(press(&mut app, "k", &titles).await, row("asks-first"));

        // `[a` goes to the other one, and Enter opens the row it selected.
        assert_eq!(press(&mut app, "[a", &titles).await, row("asks-last"));
        assert_eq!(
            zone_and_marked_rows(&mut app, &titles),
            zone_with_mark_on("Sessions", "asks-last"),
            "{zone_name}: after [a"
        );
        assert_eq!(press_enter(&mut app, &titles).await, opened("asks-last"));
    }
}

#[tokio::test]
async fn a_scheduled_job_session_that_needs_the_operator_is_selected_in_the_jobs_zone() {
    use SessionKind::Standard;
    let quiet = session("runs-quietly", Standard, SessionStatus::Running);
    let first = session("asks-first", Standard, SessionStatus::WaitingApproval);
    let asking_job = job_session("asks-from-a-job", SessionStatus::WaitingApproval, 0);
    let last = session("asks-last", Standard, SessionStatus::WaitingApproval);
    let older_job = job_session("nightly-job", SessionStatus::Completed, 1);
    let titles = titles_of(&[&quiet, &first, &asking_job, &last, &older_job]);
    let (quiet_id, first_id, last_id) = (quiet.id, first.id, last.id);
    let (asking_job_id, older_job_id) = (asking_job.id, older_job.id);
    let mut app = app_with(vec![quiet, first, asking_job, last, older_job], None);
    select_row(&mut app, quiet_id);
    assert_eq!(
        attention_session_ids(&app),
        [first_id, asking_job_id, last_id]
    );
    assert_eq!(
        app.filtered_jobs_order,
        [asking_job_id, older_job_id],
        "the Jobs zone has both job sessions, the newer first, and the main list neither"
    );

    assert_eq!(press(&mut app, "]a", &titles).await, row("asks-first"));
    assert_eq!(
        zone_and_marked_rows(&mut app, &titles),
        zone_with_mark_on("Sessions", "asks-first")
    );

    // The next one has its row in the Jobs zone: the list shows that zone
    // with the cursor on the row, and `j` and `k` move from it there.
    assert_eq!(press(&mut app, "]a", &titles).await, row("asks-from-a-job"));
    assert_eq!(
        zone_and_marked_rows(&mut app, &titles),
        zone_with_mark_on("Jobs", "asks-from-a-job")
    );
    assert_eq!(press(&mut app, "j", &titles).await, row("nightly-job"));
    assert_eq!(press(&mut app, "k", &titles).await, row("asks-from-a-job"));

    // On to a main row, and back.
    assert_eq!(press(&mut app, "]a", &titles).await, row("asks-last"));
    assert_eq!(
        zone_and_marked_rows(&mut app, &titles),
        zone_with_mark_on("Sessions", "asks-last")
    );
    assert_eq!(press(&mut app, "[a", &titles).await, row("asks-from-a-job"));
    assert_eq!(
        zone_and_marked_rows(&mut app, &titles),
        zone_with_mark_on("Jobs", "asks-from-a-job")
    );
    assert_eq!(
        press_enter(&mut app, &titles).await,
        opened("asks-from-a-job")
    );
}
