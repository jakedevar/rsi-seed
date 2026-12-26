//! The Sandbox Diff view on a drawn screen, at 80x24 and 100x30: opened by
//! its command and by its key, over real temporary repositories.

use super::{NO_SESSION_LINE, apply_sandbox_diff_result};
use crate::app::App;
use crate::app::app_test_helpers as helpers;
use crate::types::OverlayState;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use rsi_tui_base::sandbox_diff::{
    BringBack, Part, SandboxDiffRequest, SandboxDiffView, SandboxReading, bring_back_commands,
};
use rsi_tui_base::vim_textarea::{ClipboardBackend, set_clipboard_backend};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use uuid::Uuid;

const SIZES: [(u16, u16); 2] = [(80, 24), (100, 30)];

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("git starts");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str, message: &str) -> String {
    std::fs::write(dir.join(file), text).expect("write");
    git(dir, &["add", "--", file]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

struct Fixture {
    dir: tempfile::TempDir,
    project: PathBuf,
    sandbox: PathBuf,
    /// Where one more directory of this fixture goes.
    place: Place,
}

/// The least number of bytes in every path a long fixture puts on the screen.
/// On the hub a test job's TMPDIR alone has 80 bytes, so a path of a fixture
/// has about 85 there and wraps where a short one does not (#1380, hub L14-1).
const LONG_PATH_BYTES: usize = 85;

/// The number of bytes of every path the exact fixture puts on the screen,
/// on every host. A test job of the hub has a TMPDIR of 80 or 81 bytes, so
/// there the paths of the plain fixture have 110 or 111 bytes and those of
/// the long one 119 or 120. With one length everywhere the hub's jobs and
/// any other host's draw the same rows (#1380, lane 15).
const EXACT_PATH_BYTES: usize = 125;

/// The longest name the exact fixture places: `project` and `sandbox`.
const LONGEST_NAME: usize = "project".len();

/// The most bytes a path of the plain or of the long fixture may have. The
/// bodies look for a whole command on screens ten rows apart (`every_page`,
/// `some_page_shows`). At 80 columns a command has ten rows for a path of up
/// to 142 bytes; from 143 on it has more, and whether it is found then
/// depends on the row it starts on.
const MOST_PATH_BYTES: usize = 142;

/// Where the directory `name` of a fixture goes below its temporary
/// directory.
type Place = fn(&Path, &str) -> PathBuf;

/// `Ok` when the longest path the `kind` fixture makes below a directory of
/// `dir_bytes` bytes has `MOST_PATH_BYTES` bytes or fewer: the path of
/// `project`, behind `padding_bytes` of padding and its slash when the
/// fixture pads. Otherwise the words that name TMPDIR's length and the
/// longest TMPDIR the fixture supports.
fn within_the_most_path_bytes(
    kind: &str,
    dir_bytes: usize,
    padding_bytes: Option<usize>,
    tmpdir_bytes: usize,
) -> Result<(), String> {
    let padded = padding_bytes.map_or(0, |padding| "/".len() + padding);
    let longest_path = dir_bytes + padded + "/".len() + LONGEST_NAME;
    if longest_path <= MOST_PATH_BYTES {
        return Ok(());
    }
    let longest = tmpdir_bytes.saturating_sub(longest_path - MOST_PATH_BYTES);
    Err(format!(
        "TMPDIR has {tmpdir_bytes} bytes. The {kind} fixture supports a TMPDIR of {longest} bytes at most: its paths may have {MOST_PATH_BYTES} bytes, and with a longer path a command has more rows than the screen tests step by."
    ))
}

/// In the temporary directory itself: paths as short as TMPDIR lets them be.
/// Panics when TMPDIR is too long for the bodies that use it: a path of more
/// than `MOST_PATH_BYTES` bytes is never made.
fn short_place(dir: &Path, name: &str) -> PathBuf {
    let tmpdir_bytes = std::env::temp_dir().as_os_str().len();
    within_the_most_path_bytes("plain", dir.as_os_str().len(), None, tmpdir_bytes)
        .unwrap_or_else(|why| panic!("{why} The fixture's directory is {dir:?}."));
    dir.join(name)
}

/// The bytes of padding the long fixture puts below a directory of
/// `dir_bytes` bytes: as many as give `<dir>/<padding>/gone`
/// `LONG_PATH_BYTES` bytes, and eight at least.
fn long_padding(dir_bytes: usize) -> usize {
    let without_padding = dir_bytes + "/".len() + "/gone".len();
    LONG_PATH_BYTES.saturating_sub(without_padding).max(8)
}

/// In a directory below `dir` with a name so long that the shortest path a
/// fixture makes in it, `<base>/gone`, has `LONG_PATH_BYTES` bytes or more,
/// whatever TMPDIR is. Panics when TMPDIR is too long for the bodies that use
/// it, before it makes a directory: a path of more than `MOST_PATH_BYTES`
/// bytes is never made.
fn long_place(dir: &Path, name: &str) -> PathBuf {
    let dir_bytes = dir.as_os_str().len();
    let padding = long_padding(dir_bytes);
    let tmpdir_bytes = std::env::temp_dir().as_os_str().len();
    within_the_most_path_bytes("long", dir_bytes, Some(padding), tmpdir_bytes)
        .unwrap_or_else(|why| panic!("{why} The fixture's directory is {dir:?}."));
    let base = dir.join("p".repeat(padding));
    std::fs::create_dir_all(&base).expect("padded directory");
    assert!(base.join("gone").as_os_str().len() >= LONG_PATH_BYTES);
    base.join(name)
}

/// The bytes of padding that give `<dir>/<padding>/<name>` exactly
/// `EXACT_PATH_BYTES` bytes, where `dir` has `dir_bytes`. A TMPDIR too long
/// to leave one byte of padding for the longest name is refused in words
/// that name its length and the longest the fixture supports.
fn exact_padding(dir_bytes: usize, name: &str, tmpdir_bytes: usize) -> Result<usize, String> {
    let without_padding = |name_bytes: usize| dir_bytes + "/".len() + "/".len() + name_bytes;
    if without_padding(LONGEST_NAME) >= EXACT_PATH_BYTES {
        let longest =
            (tmpdir_bytes + EXACT_PATH_BYTES).saturating_sub(without_padding(LONGEST_NAME) + 1);
        return Err(format!(
            "TMPDIR has {tmpdir_bytes} bytes. The fixture whose paths have exactly {EXACT_PATH_BYTES} bytes supports a TMPDIR of {longest} bytes at most."
        ));
    }
    Ok(EXACT_PATH_BYTES - without_padding(name.len()))
}

/// In a directory below `dir` whose name is as long as gives the path
/// exactly `EXACT_PATH_BYTES` bytes, whatever TMPDIR is. Names of one length
/// share their directory. Panics when TMPDIR is too long for that: a longer
/// path is never made.
fn exact_place(dir: &Path, name: &str) -> PathBuf {
    assert!(name.len() <= LONGEST_NAME, "{name:?}");
    let tmpdir_bytes = std::env::temp_dir().as_os_str().len();
    let padding = exact_padding(dir.as_os_str().len(), name, tmpdir_bytes)
        .unwrap_or_else(|why| panic!("{why} The fixture's directory is {dir:?}."));
    let base = dir.join("p".repeat(padding));
    std::fs::create_dir_all(&base).expect("padded directory");
    let path = base.join(name);
    assert_eq!(path.as_os_str().len(), EXACT_PATH_BYTES, "{path:?}");
    path
}

/// A project with one commit and a sandbox made from it on `seed/<session>`.
fn fixture(session: Uuid) -> Fixture {
    fixture_below(session, short_place)
}

/// The same fixture with a project path and a sandbox path of
/// `LONG_PATH_BYTES` bytes or more.
fn long_fixture(session: Uuid) -> Fixture {
    let fixture = fixture_below(session, long_place);
    for path in [&fixture.project, &fixture.sandbox] {
        assert!(path.as_os_str().len() >= LONG_PATH_BYTES, "{path:?}");
    }
    fixture
}

/// The same fixture with a project path and a sandbox path of exactly
/// `EXACT_PATH_BYTES` bytes each.
fn exact_fixture(session: Uuid) -> Fixture {
    let fixture = fixture_below(session, exact_place);
    for path in [&fixture.project, &fixture.sandbox] {
        assert_eq!(path.as_os_str().len(), EXACT_PATH_BYTES, "{path:?}");
    }
    fixture
}

fn fixture_below(session: Uuid, place: Place) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("seed-diff-view-")
        .tempdir()
        .expect("tempdir");
    let project = place(dir.path(), "project");
    let sandbox = place(dir.path(), "sandbox");
    let base = project.parent().expect("the project's directory");
    assert_eq!(sandbox.parent(), Some(base));
    std::fs::create_dir(&project).expect("project");
    git(&project, &["init", "-q", "--initial-branch=main"]);
    commit(&project, "a.txt", "one\n", "base");
    git(
        base,
        &["clone", "-q", "--no-hardlinks", "project", "sandbox"],
    );
    git(
        &sandbox,
        &["checkout", "-q", "-b", &format!("seed/{session}")],
    );
    Fixture {
        dir,
        project,
        sandbox,
        place,
    }
}

/// The fetch every offered command starts with.
fn fetch_of(fixture: &Fixture, session: Uuid) -> String {
    format!(
        "git -C '{}' fetch --upload-pack='git --no-lazy-fetch upload-pack' '{}' refs/heads/seed/{session}",
        fixture.project.display(),
        fixture.sandbox.display()
    )
}

/// The line that names the commit every command brings.
fn pinned_line(head: &str) -> String {
    format!(
        "Each command brings exactly commit {}, the sandbox's HEAD when this view read it. Commits made after this read are not brought in: press r to read again first.",
        &head[..8]
    )
}

/// An app whose selected session has `sandbox` as its sandbox and `project`
/// as its working directory.
fn app_with(sandbox: Option<&Path>, project: &Path) -> (App, Uuid) {
    let mut app = helpers::with_session_list(2);
    let session = app.selected_session_id().expect("selected session");
    let row = &mut app.sessions.get_mut(&session).expect("session").session;
    row.sandbox_root = sandbox.map(Path::to_path_buf);
    row.working_dir = project.to_path_buf();
    (app, session)
}

async fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    crate::event::step_once(app, KeyEvent::new(code, modifiers)).await;
}

async fn open_with_the_key(app: &mut App) {
    for key in [' ', 'g', 'd'] {
        press(app, KeyCode::Char(key), KeyModifiers::NONE).await;
    }
}

/// Waits for the read the view started and puts its result into the view, as
/// the event loop does.
async fn settle(app: &mut App) {
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        app.sandbox_diff_rx.recv(),
    )
    .await
    .expect("the read ends")
    .expect("a result");
    assert!(apply_sandbox_diff_result(app, result));
}

fn screen(app: &mut App, (width, height): (u16, u16)) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

/// `text` without blanks: a line the view wrapped, even in the middle of a
/// long path, reads as it was written.
fn squashed(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// What one screen row holds of the view: its title row from corner to
/// corner, or what stands between its two side borders. Nothing of the
/// screen behind the view.
fn inside_the_view(row: &str) -> &str {
    let between = |open: char, close: char| {
        let start = row.find(open)? + open.len_utf8();
        let end = row.rfind(close)?;
        row.get(start..end)
    };
    between('┌', '┐')
        .or_else(|| between('│', '│'))
        .unwrap_or_default()
}

fn shows(rows: &[String], text: &str) -> bool {
    let view: String = rows.iter().map(|row| inside_the_view(row)).collect();
    squashed(&view).contains(&squashed(text))
}

/// Every screen of the view from its top to its end, a half page at a time.
async fn every_page(app: &mut App, size: (u16, u16)) -> Vec<Vec<String>> {
    press(app, KeyCode::Char('g'), KeyModifiers::NONE).await;
    let mut pages = vec![screen(app, size)];
    for _ in 0..400 {
        press(app, KeyCode::Char('d'), KeyModifiers::CONTROL).await;
        let page = screen(app, size);
        if pages.last() == Some(&page) {
            break;
        }
        pages.push(page);
    }
    pages
}

fn some_page_shows(pages: &[Vec<String>], text: &str) -> bool {
    pages.iter().any(|page| shows(page, text))
}

struct Recorder(Rc<RefCell<Vec<String>>>);

impl ClipboardBackend for Recorder {
    fn read(&self) -> Option<String> {
        None
    }

    fn write(&self, text: &str) {
        self.0.borrow_mut().push(text.to_string());
    }
}

fn view_is_open(app: &App) -> bool {
    matches!(app.overlay, OverlayState::SandboxDiff(..))
}

/// The lengths the two padded fixtures draw, for every name a test places.
#[test]
fn every_path_of_the_exact_fixture_has_125_bytes_and_of_the_long_one_85_or_more() {
    let names = ["project", "sandbox", "plain", "gone", "unborn"];
    let exact = exact_fixture(Uuid::new_v4());
    assert_eq!(EXACT_PATH_BYTES, 125);
    for name in names {
        let path = (exact.place)(exact.dir.path(), name);
        assert_eq!(path.as_os_str().len(), 125, "{path:?}");
    }
    assert_eq!(exact.project, (exact.place)(exact.dir.path(), "project"));
    assert_eq!(exact.sandbox, (exact.place)(exact.dir.path(), "sandbox"));

    let long = long_fixture(Uuid::new_v4());
    for name in names {
        let path = (long.place)(long.dir.path(), name);
        assert!(path.as_os_str().len() >= 85, "{path:?}");
    }
}

/// A test job of the hub has a TMPDIR of 80 or 81 bytes, and the directory a
/// fixture makes in it has 22 bytes more (`/seed-diff-view-` and six
/// characters).
#[test]
fn the_exact_fixture_supports_a_tmpdir_of_93_bytes_and_says_so_for_a_longer_one() {
    let dir_in = |tmpdir: usize| tmpdir + "/seed-diff-view-XXXXXX".len();
    for (tmpdir, name, padding) in [
        (4, "project", 90),
        (80, "project", 14),
        (81, "sandbox", 13),
        (81, "unborn", 14),
        (81, "plain", 15),
        (81, "gone", 16),
        (93, "project", 1),
        (93, "gone", 4),
    ] {
        assert_eq!(
            exact_padding(dir_in(tmpdir), name, tmpdir),
            Ok(padding),
            "a TMPDIR of {tmpdir} bytes, {name}"
        );
        let path = dir_in(tmpdir) + "/".len() + padding + "/".len() + name.len();
        assert_eq!(path, 125, "a TMPDIR of {tmpdir} bytes, {name}");
    }
    for name in ["project", "gone"] {
        assert_eq!(
            exact_padding(dir_in(94), name, 94),
            Err(
                "TMPDIR has 94 bytes. The fixture whose paths have exactly 125 bytes supports a TMPDIR of 93 bytes at most."
                    .to_string()
            ),
            "{name}"
        );
    }
    assert_eq!(
        exact_padding(dir_in(200), "project", 200),
        Err(
            "TMPDIR has 200 bytes. The fixture whose paths have exactly 125 bytes supports a TMPDIR of 93 bytes at most."
                .to_string()
        )
    );
}

#[test]
#[should_panic(expected = "The fixture whose paths have exactly 125 bytes supports a TMPDIR of")]
fn the_exact_fixture_panics_below_a_directory_too_long_for_it() {
    let too_long = PathBuf::from(format!("/{}", "x".repeat(EXACT_PATH_BYTES)));
    exact_place(&too_long, "project");
}

/// The plain and the long fixture below a temporary directory of each length:
/// the directory a fixture makes in TMPDIR has 22 bytes more (`/seed-diff-view-`
/// and six characters). The lengths are handed in; no TMPDIR is set.
#[test]
fn the_plain_fixture_supports_a_tmpdir_of_112_bytes_and_the_long_one_103_and_each_says_so() {
    let dir_in = |tmpdir: usize| tmpdir + "/seed-diff-view-XXXXXX".len();
    let plain = |tmpdir: usize| within_the_most_path_bytes("plain", dir_in(tmpdir), None, tmpdir);
    let long = |tmpdir: usize| {
        let padding = long_padding(dir_in(tmpdir));
        within_the_most_path_bytes("long", dir_in(tmpdir), Some(padding), tmpdir)
    };
    let refusal = |tmpdir: usize, kind: &str, longest: usize| {
        Err(format!(
            "TMPDIR has {tmpdir} bytes. The {kind} fixture supports a TMPDIR of {longest} bytes at most: its paths may have 142 bytes, and with a longer path a command has more rows than the screen tests step by."
        ))
    };
    assert_eq!(MOST_PATH_BYTES, 142);

    // The plain fixture: `<TMPDIR>/seed-diff-view-XXXXXX/project`.
    for tmpdir in [4, 80, 81, 112] {
        assert_eq!(plain(tmpdir), Ok(()), "a TMPDIR of {tmpdir} bytes");
    }
    assert_eq!(dir_in(112) + "/project".len(), 142);
    for tmpdir in [113, 114, 200] {
        assert_eq!(plain(tmpdir), refusal(tmpdir, "plain", 112));
    }

    // The long fixture pads to 85 bytes, and by eight bytes at least.
    assert_eq!(long_padding(dir_in(4)), 53);
    assert_eq!(dir_in(4) + "/".len() + 53 + "/gone".len(), 85);
    assert_eq!(long_padding(dir_in(80)), 8);
    for tmpdir in [4, 80, 81, 103] {
        assert_eq!(long(tmpdir), Ok(()), "a TMPDIR of {tmpdir} bytes");
    }
    assert_eq!(dir_in(103) + "/pppppppp".len() + "/project".len(), 142);
    for tmpdir in [104, 105, 200] {
        assert_eq!(long(tmpdir), refusal(tmpdir, "long", 103));
    }
}

/// The directory is handed to the fixture: one below which `project` would
/// have 143 bytes.
#[test]
#[should_panic(expected = "The plain fixture supports a TMPDIR of")]
fn the_plain_fixture_panics_below_a_directory_too_long_for_it() {
    let too_long = PathBuf::from(format!(
        "/{}",
        "x".repeat(MOST_PATH_BYTES - "/project".len())
    ));
    assert_eq!(too_long.join("project").as_os_str().len(), 143);
    short_place(&too_long, "gone");
}

#[test]
#[should_panic(expected = "The long fixture supports a TMPDIR of")]
fn the_long_fixture_panics_below_a_directory_too_long_for_it_and_makes_no_directory() {
    let too_long = PathBuf::from(format!(
        "/{}",
        "x".repeat(MOST_PATH_BYTES - "/pppppppp/project".len())
    ));
    assert_eq!(
        too_long.join("pppppppp/project").as_os_str().len(),
        143,
        "the long fixture pads by eight bytes below a directory this long"
    );
    long_place(&too_long, "gone");
}

/// The longest directory each fixture takes: the path it makes has 142 bytes.
#[test]
fn the_plain_and_the_long_fixture_place_a_path_of_142_bytes_below_the_longest_directory() {
    let holder = tempfile::Builder::new()
        .prefix("seed-diff-view-")
        .tempdir()
        .expect("tempdir");
    let below = |bytes: usize| {
        let padding = bytes
            .checked_sub(holder.path().as_os_str().len() + "/".len())
            .filter(|padding| *padding > 0)
            .unwrap_or_else(|| {
                panic!(
                    "TMPDIR is too long for a directory of {bytes} bytes below {:?}.",
                    holder.path()
                )
            });
        holder.path().join("d".repeat(padding))
    };

    let plain_dir = below(MOST_PATH_BYTES - "/project".len());
    let project = short_place(&plain_dir, "project");
    assert_eq!(project.as_os_str().len(), 142, "{project:?}");
    assert_eq!(project, plain_dir.join("project"));

    let long_dir = below(MOST_PATH_BYTES - "/pppppppp/project".len());
    let project = long_place(&long_dir, "project");
    assert_eq!(project.as_os_str().len(), 142, "{project:?}");
    assert!(project.parent().is_some_and(Path::is_dir), "{project:?}");
}

#[tokio::test]
async fn the_command_and_the_key_open_the_view_which_reads_then_shows_all_five_parts() {
    the_view_opens_reads_and_shows_all_five_parts(fixture, &[(SIZES[0], false), (SIZES[1], true)])
        .await;
}

#[tokio::test]
async fn with_long_paths_the_view_opens_reads_and_shows_all_five_parts_at_80x24() {
    the_view_opens_reads_and_shows_all_five_parts(
        long_fixture,
        &[(SIZES[0], false), (SIZES[0], true)],
    )
    .await;
}

#[tokio::test]
async fn with_125_byte_paths_the_view_opens_reads_and_shows_all_five_parts() {
    the_view_opens_reads_and_shows_all_five_parts(
        exact_fixture,
        &[
            (SIZES[0], false),
            (SIZES[0], true),
            (SIZES[1], false),
            (SIZES[1], true),
        ],
    )
    .await;
}

async fn the_view_opens_reads_and_shows_all_five_parts(
    make: fn(Uuid) -> Fixture,
    openings: &[((u16, u16), bool)],
) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let fixture = make(session);
    {
        let row = &mut app.sessions.get_mut(&session).expect("session").session;
        row.sandbox_root = Some(fixture.sandbox.clone());
        row.working_dir = fixture.project.clone();
    }
    let base = git(&fixture.project, &["rev-parse", "HEAD"]);
    commit(&fixture.sandbox, "a.txt", "one\ntwo\n", "first change");
    let head = commit(&fixture.sandbox, "b.txt", "three\n", "second change");
    std::fs::write(fixture.sandbox.join("a.txt"), "one\ntwo\ndirty\n").expect("dirty");
    std::fs::write(fixture.sandbox.join("untracked.txt"), "new\n").expect("untracked");

    let project = fixture.project.display().to_string();
    let fetch = fetch_of(&fixture, session);
    let inspect = format!("{fetch} && git -C '{project}' diff HEAD..{head}");
    let bring_in = format!("{fetch} && git -C '{project}' merge --ff-only {head}");

    for &(size, by_key) in openings {
        if by_key {
            open_with_the_key(&mut app).await;
        } else {
            crate::action_handler::dispatch_command(&mut app, "diff").await;
        }
        assert!(view_is_open(&app));
        let reading = screen(&mut app, size);
        assert!(shows(&reading, "Sandbox Diff: session"), "{reading:#?}");
        assert!(shows(&reading, "Reading the sandbox..."), "{reading:#?}");
        settle(&mut app).await;

        let pages = every_page(&mut app, size).await;
        let expected = [
            // 1: the branch.
            format!("seed/{session} (the expected branch of this session)"),
            // 2: status --short.
            "Uncommitted (status --short)".to_string(),
            " M a.txt".to_string(),
            "?? untracked.txt".to_string(),
            // 3: the commits ahead of the start.
            format!(
                "Commits ahead of the start {} (the newest commit shared with the project checkout)",
                &base[..8]
            ),
            format!("{} second change", &head[..8]),
            "first change".to_string(),
            // 5: the Bring-Back commands, and the commit they are pinned to.
            format!("Bring back into {project}"),
            pinned_line(&head),
            format!("> inspect: {inspect}"),
            format!("bring in: {bring_in}"),
            "Tab and Shift-Tab select a command and y copies it. Nothing runs from this view."
                .to_string(),
            // 4: the diff of the commits and of the uncommitted changes.
            "Diff: the session's commits".to_string(),
            "diff --git a/b.txt b/b.txt".to_string(),
            "+three".to_string(),
            "Diff: uncommitted changes (untracked files are listed above, not shown here)"
                .to_string(),
            "+dirty".to_string(),
        ];
        for text in &expected {
            assert!(
                some_page_shows(&pages, text),
                "{text:?} is on no page at {size:?}: {pages:#?}"
            );
        }
        assert!(pages.len() > 1, "the view scrolls at {size:?}");
        assert!(shows(
            &pages[0],
            "j/k scroll  Tab command  y copy  r read again  Esc close"
        ));

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert!(matches!(app.overlay, OverlayState::None));
    }
}

#[tokio::test]
async fn y_copies_the_selected_command_and_says_so() {
    y_copies_the_selected_command(fixture, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_y_copies_the_selected_command_and_says_so_at_80x24() {
    y_copies_the_selected_command(long_fixture, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_y_copies_the_selected_command_and_says_so() {
    y_copies_the_selected_command(exact_fixture, &SIZES).await;
}

async fn y_copies_the_selected_command(make: fn(Uuid) -> Fixture, sizes: &[(u16, u16)]) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let fixture = make(session);
    {
        let row = &mut app.sessions.get_mut(&session).expect("session").session;
        row.sandbox_root = Some(fixture.sandbox.clone());
        row.working_dir = fixture.project.clone();
    }
    let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
    let copied = Rc::new(RefCell::new(Vec::new()));
    let before = set_clipboard_backend(Rc::new(Recorder(copied.clone())));

    open_with_the_key(&mut app).await;
    settle(&mut app).await;
    let project = fixture.project.display().to_string();
    let fetch = fetch_of(&fixture, session);

    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE).await;
    assert_eq!(
        *copied.borrow(),
        [format!("{fetch} && git -C '{project}' diff HEAD..{head}")]
    );
    assert_eq!(
        helpers::notification_texts(&app),
        ["Copied the inspect command"]
    );
    for &size in sizes {
        let rows = screen(&mut app, size);
        assert!(
            rows.iter()
                .any(|row| row.contains("Copied the inspect command")),
            "{rows:#?}"
        );
        assert!(view_is_open(&app));
    }

    press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
    for &size in sizes {
        let pages = every_page(&mut app, size).await;
        assert!(some_page_shows(&pages, "> bring in: git -C"), "{pages:#?}");
    }
    let later_than_any_press = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    app.notifications
        .back_mut()
        .expect("the notice of the first copy")
        .created_at = later_than_any_press;
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE).await;
    assert_eq!(
        copied.borrow().last().map(String::as_str),
        Some(format!("{fetch} && git -C '{project}' merge --ff-only {head}").as_str())
    );
    // Two notices of one kind in a row are drawn as one, with a count.
    assert_eq!(
        helpers::notification_texts(&app),
        ["(2) Copied the bring in command"]
    );
    set_clipboard_backend(before);
}

/// The line of a view whose read ended before it had a commit.
const NO_COMMIT_LINE: &str = "No command is offered: no commit was read from the sandbox, and each command names the commit it brings.";

#[tokio::test]
async fn a_branch_that_is_not_the_sessions_and_one_without_a_commit_are_named_on_the_screen() {
    another_branch_and_no_commit_are_named(fixture, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_another_branch_and_no_commit_are_named_on_the_screen_at_80x24() {
    another_branch_and_no_commit_are_named(long_fixture, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_another_branch_and_no_commit_are_named_on_the_screen() {
    another_branch_and_no_commit_are_named(exact_fixture, &SIZES).await;
}

async fn another_branch_and_no_commit_are_named(make: fn(Uuid) -> Fixture, sizes: &[(u16, u16)]) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let fixture = make(session);
    {
        let row = &mut app.sessions.get_mut(&session).expect("session").session;
        row.sandbox_root = Some(fixture.sandbox.clone());
        row.working_dir = fixture.project.clone();
    }
    git(&fixture.sandbox, &["checkout", "-q", "-b", "other"]);
    let head = commit(&fixture.sandbox, "o.txt", "other\n", "on another branch");
    let project = fixture.project.display().to_string();
    let fetch = fetch_of(&fixture, session);

    open_with_the_key(&mut app).await;
    settle(&mut app).await;
    let expected = [
        format!(
            "other, NOT the expected branch seed/{session}. The commands below fetch seed/{session}, which may not hold the commit read here; a command then stops and changes nothing in the checkout."
        ),
        pinned_line(&head),
        format!("> inspect: {fetch} && git -C '{project}' diff HEAD..{head}"),
        format!("bring in: {fetch} && git -C '{project}' merge --ff-only {head}"),
    ];
    for &size in sizes {
        let pages = every_page(&mut app, size).await;
        for text in &expected {
            assert!(
                some_page_shows(&pages, text),
                "{text:?} is on no page at {size:?}: {pages:#?}"
            );
        }
    }
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;

    let unborn = (fixture.place)(fixture.dir.path(), "unborn");
    std::fs::create_dir(&unborn).expect("unborn");
    git(
        &unborn,
        &["init", "-q", &format!("--initial-branch=seed/{session}")],
    );
    app.sessions
        .get_mut(&session)
        .expect("session")
        .session
        .sandbox_root = Some(unborn);
    open_with_the_key(&mut app).await;
    settle(&mut app).await;
    let expected = [
        format!("seed/{session} (the expected branch of this session)"),
        "The branch has no commit yet, so there is nothing to compare.".to_string(),
        "No command is offered: the branch has no commit yet, so there is nothing to bring back."
            .to_string(),
    ];
    for &size in sizes {
        let pages = every_page(&mut app, size).await;
        for text in &expected {
            assert!(
                some_page_shows(&pages, text),
                "{text:?} is on no page at {size:?}: {pages:#?}"
            );
        }
    }
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE).await;
    assert_eq!(
        helpers::notification_texts(&app),
        ["No command to copy: this view offers none for this session"]
    );
}

#[tokio::test]
async fn each_explanation_is_on_the_screen_in_plain_words() {
    each_explanation_is_drawn(short_place, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_each_explanation_is_on_the_screen_in_plain_words_at_80x24() {
    each_explanation_is_drawn(long_place, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_each_explanation_is_on_the_screen_in_plain_words() {
    each_explanation_is_drawn(exact_place, &SIZES).await;
}

async fn each_explanation_is_drawn(place: Place, sizes: &[(u16, u16)]) {
    let scratch = tempfile::Builder::new()
        .prefix("seed-diff-view-")
        .tempdir()
        .expect("tempdir");
    let project = place(scratch.path(), "project");
    let plain = place(scratch.path(), "plain");
    let missing = place(scratch.path(), "gone");
    std::fs::create_dir(&project).expect("project");
    std::fs::create_dir(&plain).expect("plain");

    let cases = [
        (
            None,
            format!(
                "This session has no sandbox: it runs in {} itself, so there is nothing to bring back.",
                project.display()
            ),
            "No command is offered: there is no sandbox to fetch from.".to_string(),
        ),
        (
            Some(missing.clone()),
            format!(
                "The sandbox {} is not on disk: it was removed or never made.",
                missing.display()
            ),
            NO_COMMIT_LINE.to_string(),
        ),
        (
            Some(plain.clone()),
            format!(
                "{} is not a git repository: it has no .git directory.",
                plain.display()
            ),
            NO_COMMIT_LINE.to_string(),
        ),
    ];
    for (sandbox, explanation, beside) in cases {
        let (mut app, _) = app_with(sandbox.as_deref(), &project);
        open_with_the_key(&mut app).await;
        settle(&mut app).await;
        for &size in sizes {
            let pages = every_page(&mut app, size).await;
            assert!(
                some_page_shows(&pages, &explanation),
                "{explanation:?} at {size:?}: {pages:#?}"
            );
            assert!(
                some_page_shows(&pages, &beside),
                "{beside:?} at {size:?}: {pages:#?}"
            );
        }
    }

    let mut app = helpers::with_session_list(0);
    crate::action_handler::dispatch_command(&mut app, "diff").await;
    assert!(view_is_open(&app));
    for &size in sizes {
        let rows = screen(&mut app, size);
        assert!(shows(&rows, NO_SESSION_LINE), "{rows:#?}");
    }
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE).await;
    assert_eq!(
        helpers::notification_texts(&app),
        ["No command to copy: this view offers none for this session"]
    );
}

#[tokio::test]
async fn a_result_for_a_closed_or_reopened_view_is_dropped() {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let fixture = fixture(session);
    {
        let row = &mut app.sessions.get_mut(&session).expect("session").session;
        row.sandbox_root = Some(fixture.sandbox.clone());
        row.working_dir = fixture.project.clone();
    }

    // Closed before its result came.
    open_with_the_key(&mut app).await;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    let late = app.sandbox_diff_rx.recv().await.expect("a result");
    assert!(!apply_sandbox_diff_result(&mut app, late));
    assert!(matches!(app.overlay, OverlayState::None));

    // Opened again before the first result came: only the second is shown.
    open_with_the_key(&mut app).await;
    crate::action_handler::dispatch_command(&mut app, "diff").await;
    let first = app.sandbox_diff_rx.recv().await.expect("first result");
    let second = app.sandbox_diff_rx.recv().await.expect("second result");
    let (older, newer) = match first.opening < second.opening {
        true => (first, second),
        false => (second, first),
    };
    assert!(!apply_sandbox_diff_result(&mut app, older));
    let OverlayState::SandboxDiff(view) = &app.overlay else {
        panic!("the view is open");
    };
    assert!(view.reading.is_none(), "the older result was dropped");
    assert!(apply_sandbox_diff_result(&mut app, newer));
    let OverlayState::SandboxDiff(view) = &app.overlay else {
        panic!("the view is open");
    };
    assert!(view.reading.is_some());
    drop(fixture.dir);
}

/// Whether one more result comes within half a second.
async fn another_result_comes(app: &mut App) -> bool {
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        app.sandbox_diff_rx.recv(),
    )
    .await
    .is_ok()
}

#[tokio::test]
async fn r_pressed_while_the_sandbox_is_being_read_starts_no_second_read() {
    r_while_reading_starts_no_second_read(fixture, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_r_while_the_sandbox_is_being_read_starts_no_second_read_at_80x24() {
    r_while_reading_starts_no_second_read(long_fixture, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_r_while_the_sandbox_is_being_read_starts_no_second_read() {
    r_while_reading_starts_no_second_read(exact_fixture, &SIZES).await;
}

async fn r_while_reading_starts_no_second_read(make: fn(Uuid) -> Fixture, sizes: &[(u16, u16)]) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let fixture = make(session);
    {
        let row = &mut app.sessions.get_mut(&session).expect("session").session;
        row.sandbox_root = Some(fixture.sandbox.clone());
        row.working_dir = fixture.project.clone();
    }

    open_with_the_key(&mut app).await;
    let opening = app.sandbox_diff_opening;
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE).await;
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE).await;
    assert_eq!(app.sandbox_diff_opening, opening, "no read was started");
    for &size in sizes {
        let rows = screen(&mut app, size);
        assert!(shows(&rows, "Reading the sandbox..."), "{rows:#?}");
    }
    settle(&mut app).await;
    assert!(
        !another_result_comes(&mut app).await,
        "two presses, one read"
    );
    for &size in sizes {
        let rows = screen(&mut app, size);
        assert!(
            shows(
                &rows,
                &format!("seed/{session} (the expected branch of this session)")
            ),
            "{rows:#?}"
        );
    }

    // The control: once the read has ended the same key does read again,
    // once, and is ignored again until that read ends.
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE).await;
    assert_eq!(app.sandbox_diff_opening, opening + 1);
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE).await;
    assert_eq!(app.sandbox_diff_opening, opening + 1);
    for &size in sizes {
        let rows = screen(&mut app, size);
        assert!(shows(&rows, "Reading the sandbox..."), "{rows:#?}");
    }
    settle(&mut app).await;
    assert!(!another_result_comes(&mut app).await);
    drop(fixture.dir);
}

/// A session whose view offers three commands that start below the first
/// page at 80x24: fourteen untracked files, one commit of its own, and a
/// project that moved on.
struct ThreeCommands {
    fixture: Fixture,
    head: String,
    inspect: String,
    bring_in: String,
    cherry_pick: String,
}

fn three_commands(app: &mut App, session: Uuid, make: fn(Uuid) -> Fixture) -> ThreeCommands {
    let fixture = make(session);
    {
        let row = &mut app.sessions.get_mut(&session).expect("session").session;
        row.sandbox_root = Some(fixture.sandbox.clone());
        row.working_dir = fixture.project.clone();
    }
    let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
    commit(&fixture.project, "p.txt", "project\n", "project work");
    for number in 0..14 {
        std::fs::write(
            fixture.sandbox.join(format!("untracked-{number:02}.txt")),
            "new\n",
        )
        .expect("untracked");
    }
    let project = fixture.project.display().to_string();
    let fetch = fetch_of(&fixture, session);
    ThreeCommands {
        head: head.clone(),
        inspect: format!("{fetch} && git -C '{project}' diff HEAD..{head}"),
        bring_in: format!("{fetch} && git -C '{project}' merge --ff-only {head}"),
        cherry_pick: format!("{fetch} && git -C '{project}' cherry-pick HEAD..{head}"),
        fixture,
    }
}

/// What stands in the view, row by row and trimmed: the rows of its body,
/// then its last row with the position and the keys. The columns are those
/// between the two corners of the title row, so nothing of the screen behind
/// the view is taken for a part of it.
fn view_rows(rows: &[String]) -> Vec<String> {
    let top = rows
        .iter()
        .position(|row| row.contains("┌ Sandbox Diff"))
        .expect("the view's title row");
    let title: Vec<char> = rows[top].chars().collect();
    let left = title
        .iter()
        .position(|cell| *cell == '┌')
        .expect("the left corner");
    let right = title
        .iter()
        .rposition(|cell| *cell == '┐')
        .expect("the right corner");
    rows[top + 1..]
        .iter()
        .take_while(|row| row.chars().nth(left) == Some('│'))
        .map(|row| {
            let inside: String = row.chars().skip(left + 1).take(right - left - 1).collect();
            inside.trim().to_string()
        })
        .collect()
}

/// The rows of the view's body, without its last row.
fn body_rows(rows: &[String]) -> Vec<String> {
    let mut view = view_rows(rows);
    view.pop();
    view
}

/// The selected command as the screen shows it, without blanks: from the row
/// that starts with its mark to the row that ends with the commit id.
/// `None` when either row is not on the screen.
fn selected_on_screen(rows: &[String], head: &str) -> Option<String> {
    let body = body_rows(rows);
    let first = body.iter().position(|row| row.starts_with("> "))?;
    let last = first + body[first..].iter().position(|row| row.ends_with(head))?;
    Some(squashed(&body[first..=last].concat()))
}

fn marked(name: &str, command: &str) -> Option<String> {
    Some(squashed(&format!("> {name}: {command}")))
}

/// The view's rule for the selected command: the whole command is on the
/// screen, or, when the body has fewer rows than the command, the body shows
/// the command alone, from its first row on the top row.
fn assert_selected_is_shown(rows: &[String], head: &str, name: &str, command: &str, when: &str) {
    let whole = marked(name, command);
    if selected_on_screen(rows, head) == whole {
        return;
    }
    let body = squashed(&body_rows(rows).concat());
    assert!(
        !body.is_empty() && whole.is_some_and(|whole| whole.starts_with(&body)),
        "{when}: the {name} command is not whole on the screen, and the body does not show it alone from its first row: {rows:#?}"
    );
}

/// The number of the first wrapped row on the screen, read from the view's
/// last row.
fn first_row_shown(rows: &[String]) -> usize {
    let last = view_rows(rows).pop().expect("the view's last row");
    last.split('-')
        .next()
        .and_then(|number| number.parse().ok())
        .unwrap_or_else(|| panic!("the last row starts with the position: {last:?}"))
}

/// Every wrapped row of the view from its top to its end, read by scrolling
/// one row at a time: the rows of the first screen, then the last row of
/// each screen after it.
async fn whole_view(app: &mut App, size: (u16, u16)) -> Vec<String> {
    press(app, KeyCode::Char('g'), KeyModifiers::NONE).await;
    let mut shown = screen(app, size);
    let mut rows = body_rows(&shown);
    for _ in 0..4000 {
        press(app, KeyCode::Char('j'), KeyModifiers::NONE).await;
        let next = screen(app, size);
        if first_row_shown(&next) == first_row_shown(&shown) {
            break;
        }
        rows.extend(body_rows(&next).pop());
        shown = next;
    }
    rows
}

/// The rows from `first` on, joined without blanks, until they hold as many
/// characters as `text` has without its blanks; and the number of the row
/// after them. Whole rows are taken: where the screen shows more than
/// `text`, what is returned is longer than `text`.
fn rows_that_hold(rows: &[String], first: usize, text: &str) -> (String, usize) {
    let wanted = squashed(text).chars().count();
    let mut held = String::new();
    let mut next = first;
    while next < rows.len() && held.chars().count() < wanted {
        held.push_str(&squashed(&rows[next]));
        next += 1;
    }
    (held, next)
}

/// A view with three commands for a project path and a sandbox path of
/// `bytes` bytes each, and `above` rows of status over them. No sandbox is
/// read for it: the commands are those the reader writes for these paths.
fn made_up_view(session: Uuid, bytes: usize, above: usize) -> (SandboxDiffView, BringBack) {
    let head = "0123456789abcdef0123456789abcdef01234567";
    let project = PathBuf::from(format!("/{}", "p".repeat(bytes - 1)));
    let sandbox = PathBuf::from(format!("/{}", "s".repeat(bytes - 1)));
    let offer = bring_back_commands(session, &project, &sandbox, head);
    let mut view = SandboxDiffView::reading(
        SandboxDiffRequest {
            session_id: session,
            sandbox_root: Some(sandbox),
            working_dir: project,
        },
        1,
    );
    view.take(SandboxReading {
        head: Some(head.to_string()),
        branch: format!("seed/{session}"),
        branch_expected: true,
        status: Part {
            rows: (0..above).map(|file| format!("?? file-{file}")).collect(),
            note: None,
        },
        project_moved_on: true,
        bring_back: offer.clone(),
        ..SandboxReading::default()
    });
    (view, offer)
}

/// #1380, lane 15: what `some_page_shows` rests on when it looks for a whole
/// command. `every_page` moves ten rows at a time, so a text of ten rows or
/// fewer is whole on one of its screens wherever it starts, and a longer one
/// only where it happens to start. At 80 columns a command has ten rows for
/// every path length a test job has: 85 and 88 here, 110, 111, 119 and 120
/// below the hub's TMPDIR, and 125. So each command is found at each of
/// those lengths, with the commands starting on each of ten rows in turn.
/// The same holds at 141 and at 142 bytes, the most the plain and the long
/// fixture make (`MOST_PATH_BYTES`).
#[tokio::test]
async fn a_whole_command_is_on_one_half_page_screen_at_each_path_length_and_start() {
    let mut app = helpers::with_session_list(2);
    let session = Uuid::new_v4();
    for bytes in [85, 88, 110, 111, 119, 120, 125, 141, 142] {
        for above in 0..10 {
            let (view, offer) = made_up_view(session, bytes, above);
            app.overlay = OverlayState::SandboxDiff(Box::new(view));
            for size in SIZES {
                let pages = every_page(&mut app, size).await;
                for (mark, command) in [
                    ("> inspect:", &offer.inspect),
                    ("bring in:", &offer.bring_in),
                    ("cherry-pick:", &offer.cherry_pick),
                ] {
                    assert!(
                        some_page_shows(&pages, &format!("{mark} {command}")),
                        "{mark} with paths of {bytes} bytes and {above} rows above, at {size:?}: {pages:#?}"
                    );
                }
            }
        }
    }
}

/// #1380, lane 15: the paths on the screen are the paths the fixture made,
/// from their first byte to their last, at both sizes. The view draws a path
/// as the session row has it; were one drawn resolved through a link (a
/// temporary directory reached through one), or longer than it was made,
/// these rows would differ.
#[tokio::test]
async fn with_125_byte_paths_the_screen_shows_each_path_as_the_fixture_made_it() {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, exact_fixture);
    let project = offered.fixture.project.display().to_string();
    let sandbox = offered.fixture.sandbox.display().to_string();
    assert_eq!((project.len(), sandbox.len()), (125, 125));

    for size in SIZES {
        open_with_the_key(&mut app).await;
        settle(&mut app).await;
        let rows = whole_view(&mut app, size).await;

        assert_eq!(rows[0], "Sandbox", "at {size:?}: {rows:#?}");
        let (shown, next) = rows_that_hold(&rows, 1, &sandbox);
        assert_eq!(shown, squashed(&sandbox), "at {size:?}: {rows:#?}");
        assert_eq!(rows[next], "Branch", "at {size:?}: {rows:#?}");

        let heading = rows
            .iter()
            .position(|row| row.starts_with("Bring back into"))
            .expect("the heading of the commands");
        let text = format!("Bring back into {project}");
        let (shown, next) = rows_that_hold(&rows, heading, &text);
        assert_eq!(shown, squashed(&text), "at {size:?}: {rows:#?}");
        let line = squashed(&format!("{project} has moved on to"));
        let (shown, _) = rows_that_hold(&rows, next, &line);
        assert!(shown.starts_with(&line), "at {size:?}: {rows:#?}");

        for (mark, command) in [
            ("> inspect:", &offered.inspect),
            ("bring in:", &offered.bring_in),
            ("cherry-pick:", &offered.cherry_pick),
        ] {
            let first = rows
                .iter()
                .position(|row| row.starts_with(mark))
                .unwrap_or_else(|| panic!("a row starts with {mark:?} at {size:?}: {rows:#?}"));
            let text = format!("{mark} {command}");
            let (shown, next) = rows_that_hold(&rows, first, &text);
            assert_eq!(shown, squashed(&text), "at {size:?}: {rows:#?}");
            assert!(
                rows[next - 1].ends_with(offered.head.as_str()),
                "the command ends with the commit it brings at {size:?}: {rows:#?}"
            );
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    }

    // A sandbox that is not on disk: its path under the heading and in the
    // sentence that says so.
    let missing = (offered.fixture.place)(offered.fixture.dir.path(), "gone");
    let gone = missing.display().to_string();
    assert_eq!(gone.len(), 125);
    app.sessions
        .get_mut(&session)
        .expect("session")
        .session
        .sandbox_root = Some(missing);
    for size in SIZES {
        open_with_the_key(&mut app).await;
        settle(&mut app).await;
        let rows = whole_view(&mut app, size).await;

        assert_eq!(rows[0], "Sandbox", "at {size:?}: {rows:#?}");
        let (shown, next) = rows_that_hold(&rows, 1, &gone);
        assert_eq!(shown, squashed(&gone), "at {size:?}: {rows:#?}");
        let text = format!("The sandbox {gone} is not on disk: it was removed or never made.");
        let (shown, next) = rows_that_hold(&rows, next, &text);
        assert_eq!(shown, squashed(&text), "at {size:?}: {rows:#?}");
        let text = format!("Bring back into {project}");
        let (shown, next) = rows_that_hold(&rows, next, &text);
        assert_eq!(shown, squashed(&text), "at {size:?}: {rows:#?}");
        let (shown, _) = rows_that_hold(&rows, next, NO_COMMIT_LINE);
        assert_eq!(shown, squashed(NO_COMMIT_LINE), "at {size:?}: {rows:#?}");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    }
    drop(offered.fixture.dir);
}

async fn shift_tab(app: &mut App) {
    press(app, KeyCode::BackTab, KeyModifiers::SHIFT).await;
}

async fn tab_and_shift_tab_show_the_whole_command(make: fn(Uuid) -> Fixture, sizes: &[(u16, u16)]) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, make);
    let head = offered.head.as_str();

    for &size in sizes {
        open_with_the_key(&mut app).await;
        settle(&mut app).await;
        let opened = screen(&mut app, size);
        assert_eq!(first_row_shown(&opened), 1, "the view opens at the top");
        let below_the_first_page = !body_rows(&opened)
            .iter()
            .any(|row| row.starts_with("> inspect:"));
        assert!(
            below_the_first_page || size != SIZES[0],
            "the commands start below the first page at 80x24: {opened:#?}"
        );

        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        let rows = screen(&mut app, size);
        assert!(
            body_rows(&rows)
                .iter()
                .any(|row| row.starts_with("> bring in: git -C")),
            "{rows:#?}"
        );
        assert_selected_is_shown(&rows, head, "bring in", &offered.bring_in, "one Tab");
        let last = view_rows(&rows).pop().expect("the last row");
        assert!(
            last.starts_with(|first: char| first.is_ascii_digit())
                && last.ends_with("  j/k scroll  Tab command  y copy  r read again  Esc close"),
            "the last row names the position first and every key: {last:?}"
        );

        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        let rows = screen(&mut app, size);
        assert_selected_is_shown(&rows, head, "cherry-pick", &offered.cherry_pick, "two Tabs");

        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        let rows = screen(&mut app, size);
        assert_selected_is_shown(&rows, head, "inspect", &offered.inspect, "three Tabs");

        shift_tab(&mut app).await;
        let rows = screen(&mut app, size);
        assert_selected_is_shown(
            &rows,
            head,
            "cherry-pick",
            &offered.cherry_pick,
            "Shift-Tab from inspect",
        );

        shift_tab(&mut app).await;
        let rows = screen(&mut app, size);
        assert_selected_is_shown(
            &rows,
            head,
            "bring in",
            &offered.bring_in,
            "Shift-Tab from cherry-pick",
        );

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    }
    drop(offered.fixture.dir);
}

#[tokio::test]
async fn tab_and_shift_tab_bring_the_whole_selected_command_onto_the_screen() {
    tab_and_shift_tab_show_the_whole_command(fixture, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_tab_and_shift_tab_bring_the_selected_command_onto_the_screen_at_80x24() {
    tab_and_shift_tab_show_the_whole_command(long_fixture, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_tab_and_shift_tab_bring_the_selected_command_onto_the_screen() {
    tab_and_shift_tab_show_the_whole_command(exact_fixture, &SIZES).await;
}

/// #1380: a screen of ten rows gives the body five. At 80 columns the body
/// is 72 wide, and the shortest command the plain fixture can offer has 303
/// characters, which 72 columns hold in five rows or more.
const SHORT_SCREEN: (u16, u16) = (80, 10);

/// The same five rows at 100 columns, where the body is 92 wide: a command
/// of the 125-byte fixture has more than 560 characters, seven rows or more.
const SHORT_WIDE_SCREEN: (u16, u16) = (100, 10);

async fn a_tall_command_starts_on_the_top_row(make: fn(Uuid) -> Fixture, sizes: &[(u16, u16)]) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, make);

    for &size in sizes {
        open_with_the_key(&mut app).await;
        settle(&mut app).await;
        let opened = screen(&mut app, size);
        assert_eq!(body_rows(&opened).len(), 5, "{opened:#?}");
        assert_eq!(first_row_shown(&opened), 1);

        for (key, name) in [
            (KeyCode::Tab, "bring in"),
            (KeyCode::Tab, "cherry-pick"),
            (KeyCode::BackTab, "bring in"),
            (KeyCode::BackTab, "inspect"),
        ] {
            let modifiers = match key {
                KeyCode::BackTab => KeyModifiers::SHIFT,
                _ => KeyModifiers::NONE,
            };
            press(&mut app, key, modifiers).await;
            let rows = screen(&mut app, size);
            let body = body_rows(&rows);
            assert!(
                body[0].starts_with(&format!("> {name}: git -C")),
                "the first row of the {name} command is the top row at {size:?}: {rows:#?}"
            );
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    }
    drop(offered.fixture.dir);
}

#[tokio::test]
async fn a_command_with_more_rows_than_the_body_starts_on_the_top_row() {
    a_tall_command_starts_on_the_top_row(fixture, &[SHORT_SCREEN]).await;
}

#[tokio::test]
async fn with_long_paths_a_command_with_more_rows_than_the_body_starts_on_the_top_row() {
    a_tall_command_starts_on_the_top_row(long_fixture, &[SHORT_SCREEN]).await;
}

#[tokio::test]
async fn with_125_byte_paths_a_command_with_more_rows_than_the_body_starts_on_the_top_row() {
    a_tall_command_starts_on_the_top_row(exact_fixture, &[SHORT_SCREEN, SHORT_WIDE_SCREEN]).await;
}

#[tokio::test]
async fn after_a_tab_the_scroll_keys_move_the_page_as_before() {
    the_scroll_keys_move_the_page_after_a_tab(fixture, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_after_a_tab_the_scroll_keys_move_the_page_as_before_at_80x24() {
    the_scroll_keys_move_the_page_after_a_tab(long_fixture, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_after_a_tab_the_scroll_keys_move_the_page_as_before() {
    the_scroll_keys_move_the_page_after_a_tab(exact_fixture, &SIZES).await;
}

async fn the_scroll_keys_move_the_page_after_a_tab(
    make: fn(Uuid) -> Fixture,
    sizes: &[(u16, u16)],
) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, make);

    for &size in sizes {
        open_with_the_key(&mut app).await;
        settle(&mut app).await;
        let opened = body_rows(&screen(&mut app, size));

        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        let after_tab = screen(&mut app, size);
        let at = first_row_shown(&after_tab);
        assert!(at > 1, "Tab moved the page at {size:?}: {after_tab:#?}");
        let page = body_rows(&after_tab);

        press(&mut app, KeyCode::Char('k'), KeyModifiers::NONE).await;
        let up = screen(&mut app, size);
        assert_eq!(first_row_shown(&up), at - 1, "k at {size:?}");
        assert_eq!(
            body_rows(&up)[1..],
            page[..page.len() - 1],
            "k moves the page by one row at {size:?}"
        );

        press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE).await;
        let down = screen(&mut app, size);
        assert_eq!(first_row_shown(&down), at, "j at {size:?}");
        assert_eq!(body_rows(&down), page, "j at {size:?}");

        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL).await;
        let half_up = screen(&mut app, size);
        assert_eq!(
            first_row_shown(&half_up),
            at.saturating_sub(10).max(1),
            "Ctrl-U at {size:?}"
        );

        press(&mut app, KeyCode::Char('G'), KeyModifiers::SHIFT).await;
        let end = screen(&mut app, size);
        assert!(first_row_shown(&end) > at, "G at {size:?}: {end:#?}");
        assert!(shows(&end, "+three"), "the end of the view: {end:#?}");

        press(&mut app, KeyCode::Char('g'), KeyModifiers::NONE).await;
        let top = screen(&mut app, size);
        assert_eq!(first_row_shown(&top), 1, "g at {size:?}");
        assert_eq!(body_rows(&top)[..5], opened[..5], "g at {size:?}");
        assert_eq!(body_rows(&top)[0], "Sandbox");

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    }
    drop(offered.fixture.dir);
}

#[tokio::test]
async fn y_after_a_tab_copies_the_command_shown_as_selected_wherever_the_view_stands() {
    y_after_a_tab_copies_the_command_shown(fixture, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_y_after_a_tab_copies_the_command_shown_as_selected_at_80x24() {
    y_after_a_tab_copies_the_command_shown(long_fixture, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_y_after_a_tab_copies_the_command_shown_as_selected() {
    y_after_a_tab_copies_the_command_shown(exact_fixture, &SIZES).await;
}

async fn y_after_a_tab_copies_the_command_shown(make: fn(Uuid) -> Fixture, sizes: &[(u16, u16)]) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, make);
    let copied = Rc::new(RefCell::new(Vec::new()));
    let before = set_clipboard_backend(Rc::new(Recorder(copied.clone())));

    let notice = "Copied the bring in command";
    for &size in sizes {
        open_with_the_key(&mut app).await;
        settle(&mut app).await;
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        let shown = selected_on_screen(&screen(&mut app, size), &offered.head);

        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE).await;
        let held = copied.borrow().last().cloned().expect("a copied command");
        assert_eq!(held, offered.bring_in, "the clipboard holds it whole");
        assert_eq!(
            shown,
            marked("bring in", &held),
            "what was copied is what the screen showed as selected at {size:?}"
        );
        let notices = helpers::notification_texts(&app);
        assert!(
            !notices.is_empty() && notices.iter().all(|text| text.ends_with(notice)),
            "the notice names the command: {notices:?}"
        );
        let rows = screen(&mut app, size);
        assert!(rows[0].contains(notice), "{rows:#?}");

        press(&mut app, KeyCode::Char('g'), KeyModifiers::NONE).await;
        let top = screen(&mut app, size);
        assert_eq!(first_row_shown(&top), 1);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE).await;
        assert_eq!(
            copied.borrow().last(),
            Some(&offered.bring_in),
            "scrolled away from it, y still copies the selected command"
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    }
    assert_eq!(copied.borrow().len(), 2 * sizes.len());
    set_clipboard_backend(before);
    drop(offered.fixture.dir);
}

#[tokio::test]
async fn in_a_view_that_offers_no_command_tab_and_shift_tab_change_nothing() {
    without_a_command_the_selecting_keys_change_nothing(short_place, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_in_a_view_that_offers_no_command_tab_and_shift_tab_change_nothing() {
    without_a_command_the_selecting_keys_change_nothing(long_place, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_in_a_view_that_offers_no_command_tab_and_shift_tab_change_nothing() {
    without_a_command_the_selecting_keys_change_nothing(exact_place, &SIZES).await;
}

async fn without_a_command_the_selecting_keys_change_nothing(place: Place, sizes: &[(u16, u16)]) {
    let scratch = tempfile::Builder::new()
        .prefix("seed-diff-view-")
        .tempdir()
        .expect("tempdir");
    let project = place(scratch.path(), "project");
    let missing = place(scratch.path(), "gone");
    std::fs::create_dir(&project).expect("project");
    let (mut app, _) = app_with(Some(&missing), &project);

    open_with_the_key(&mut app).await;
    settle(&mut app).await;
    for &size in sizes {
        let drawn = screen(&mut app, size);
        assert!(shows(&drawn, NO_COMMIT_LINE), "{drawn:#?}");
        let before = view_rows(&drawn);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        assert_eq!(
            view_rows(&screen(&mut app, size)),
            before,
            "Tab at {size:?}"
        );
        shift_tab(&mut app).await;
        let after = view_rows(&screen(&mut app, size));
        assert_eq!(after, before, "Shift-Tab at {size:?}");
    }
    assert!(view_is_open(&app));
}

#[tokio::test]
async fn r_keeps_the_selected_command_and_the_rows_on_the_screen() {
    r_keeps_the_command_and_the_rows(fixture, &SIZES).await;
}

#[tokio::test]
async fn with_long_paths_r_keeps_the_selected_command_and_the_rows_on_the_screen_at_80x24() {
    r_keeps_the_command_and_the_rows(long_fixture, &SIZES[..1]).await;
}

#[tokio::test]
async fn with_125_byte_paths_r_keeps_the_selected_command_and_the_rows_on_the_screen() {
    r_keeps_the_command_and_the_rows(exact_fixture, &SIZES).await;
}

async fn r_keeps_the_command_and_the_rows(make: fn(Uuid) -> Fixture, sizes: &[(u16, u16)]) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, make);

    for &size in sizes {
        open_with_the_key(&mut app).await;
        settle(&mut app).await;
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        let before = view_rows(&screen(&mut app, size));
        assert_eq!(
            selected_on_screen(&screen(&mut app, size), &offered.head),
            marked("cherry-pick", &offered.cherry_pick)
        );

        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE).await;
        let reading = screen(&mut app, size);
        assert!(shows(&reading, "Reading the sandbox..."), "{reading:#?}");
        assert_eq!(first_row_shown(&reading), 1);
        settle(&mut app).await;
        assert_eq!(
            view_rows(&screen(&mut app, size)),
            before,
            "the same rows after r at {size:?}"
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    }

    open_with_the_key(&mut app).await;
    settle(&mut app).await;
    shift_tab(&mut app).await;
    let rows = screen(&mut app, SIZES[0]);
    assert_eq!(
        selected_on_screen(&rows, &offered.head),
        marked("cherry-pick", &offered.cherry_pick)
    );
    git(
        &offered.fixture.project,
        &["reset", "-q", "--hard", "HEAD~1"],
    );
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE).await;
    settle(&mut app).await;
    for &size in sizes {
        let pages = every_page(&mut app, size).await;
        assert!(
            some_page_shows(&pages, &format!("> inspect: {}", offered.inspect)),
            "the project is back where the session started, so the read offers no cherry-pick command and the first command is selected: {pages:#?}"
        );
        assert!(
            some_page_shows(&pages, &format!("bring in: {}", offered.bring_in)),
            "{pages:#?}"
        );
    }
    drop(offered.fixture.dir);
}

/// A terminal of twelve rows: the body of the view has seven.
const LOW_SCREEN: (u16, u16) = (80, 12);
const LOW_WIDE_SCREEN: (u16, u16) = (100, 12);

/// The size a command is selected at, and the size the terminal then gets:
/// narrower and lower, wider and taller, and lower only at each width.
const RESIZES: [((u16, u16), (u16, u16)); 4] = [
    (SIZES[1], SIZES[0]),
    (SIZES[0], SIZES[1]),
    (SIZES[0], LOW_SCREEN),
    (SIZES[1], LOW_WIDE_SCREEN),
];

/// #1380, lane 15: a draw at another size wraps the rows anew. From a key
/// that selects until a key that scrolls, each such draw shows the selected
/// command by the rule of the draw after the key.
async fn a_resize_after_a_tab_shows_the_selected_command_again(make: fn(Uuid) -> Fixture) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, make);
    let head = offered.head.as_str();

    for (from, to) in RESIZES {
        open_with_the_key(&mut app).await;
        settle(&mut app).await;

        press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
        for (size, when) in [
            (from, "after Tab"),
            (to, "after the resize"),
            (from, "after the resize back"),
        ] {
            let rows = screen(&mut app, size);
            let when = format!("{when}, at {size:?} of {from:?} and {to:?}");
            assert_selected_is_shown(&rows, head, "bring in", &offered.bring_in, &when);
        }

        // Reading again is no key that scrolls: the result, first drawn at
        // the other size, shows the command too.
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE).await;
        settle(&mut app).await;
        let rows = screen(&mut app, to);
        let when = format!("after r and a resize from {from:?} to {to:?}");
        assert_selected_is_shown(&rows, head, "bring in", &offered.bring_in, &when);

        shift_tab(&mut app).await;
        for (size, when) in [(to, "after Shift-Tab"), (from, "after the resize")] {
            let rows = screen(&mut app, size);
            let when = format!("{when}, at {size:?} of {from:?} and {to:?}");
            assert_selected_is_shown(&rows, head, "inspect", &offered.inspect, &when);
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
    }
    drop(offered.fixture.dir);
}

#[tokio::test]
async fn after_a_tab_a_draw_at_another_size_shows_the_whole_selected_command_again() {
    a_resize_after_a_tab_shows_the_selected_command_again(fixture).await;
}

#[tokio::test]
async fn with_125_byte_paths_after_a_tab_a_draw_at_another_size_shows_the_selected_command_again() {
    a_resize_after_a_tab_shows_the_selected_command_again(exact_fixture).await;
}

async fn a_resize_after_a_scroll_key_keeps_the_view_where_it_is(make: fn(Uuid) -> Fixture) {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, make);
    let head = offered.head.as_str();
    let (wide, narrow) = (SIZES[1], SIZES[0]);

    open_with_the_key(&mut app).await;
    settle(&mut app).await;
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
    let after_tab = screen(&mut app, wide);
    assert_selected_is_shown(&after_tab, head, "bring in", &offered.bring_in, "after Tab");
    let at = first_row_shown(&after_tab);
    assert!(at > 1, "Tab moved the page: {after_tab:#?}");

    press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE).await;
    for size in [wide, narrow, LOW_SCREEN, wide] {
        let rows = screen(&mut app, size);
        assert_eq!(
            first_row_shown(&rows),
            at + 1,
            "after j the view stays at the row the operator scrolled to, at {size:?}: {rows:#?}"
        );
    }

    // The control: the same view, asked again, stands elsewhere at the
    // narrow size. So the draws above did not follow the command.
    shift_tab(&mut app).await;
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE).await;
    let rows = screen(&mut app, narrow);
    assert_selected_is_shown(&rows, head, "bring in", &offered.bring_in, "asked again");
    assert_ne!(first_row_shown(&rows), at + 1, "{rows:#?}");
    drop(offered.fixture.dir);
}

#[tokio::test]
async fn after_a_tab_and_a_scroll_key_a_resize_does_not_pull_the_view_back_to_the_command() {
    a_resize_after_a_scroll_key_keeps_the_view_where_it_is(fixture).await;
}

#[tokio::test]
async fn with_125_byte_paths_after_a_tab_and_a_scroll_key_a_resize_does_not_pull_the_view_back() {
    a_resize_after_a_scroll_key_keeps_the_view_where_it_is(exact_fixture).await;
}

#[tokio::test]
async fn a_view_that_was_never_asked_to_show_a_command_does_not_jump_on_a_resize() {
    let (mut app, session) = app_with(None, Path::new("/unset"));
    let offered = three_commands(&mut app, session, exact_fixture);
    let sizes = [SIZES[1], SIZES[0], LOW_SCREEN, LOW_WIDE_SCREEN, SIZES[1]];

    open_with_the_key(&mut app).await;
    settle(&mut app).await;
    for size in sizes {
        let rows = screen(&mut app, size);
        assert_eq!(first_row_shown(&rows), 1, "at {size:?}: {rows:#?}");
        assert_eq!(body_rows(&rows)[0], "Sandbox", "at {size:?}: {rows:#?}");
    }

    for _ in 0..3 {
        press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE).await;
    }
    for size in sizes {
        let rows = screen(&mut app, size);
        assert_eq!(first_row_shown(&rows), 4, "at {size:?}: {rows:#?}");
    }
    drop(offered.fixture.dir);
}
