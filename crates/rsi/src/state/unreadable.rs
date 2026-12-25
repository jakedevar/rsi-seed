//! What a start of the terminal does with a `state.json` it cannot read.
//!
//! The file is the operator's kept state. One that is there and cannot be
//! read is renamed in its own directory, so that no save of this run writes
//! over it. When it cannot be renamed, this run saves nothing to it. The
//! operator is told once which of the two happened and where the read
//! stopped. Nothing of the file's content goes into the notice or the log,
//! and nothing here deletes a file.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Utc};

use super::PersistedState;

/// The kept state as a start of the terminal reads it.
#[derive(Debug, Default)]
pub struct LoadedState {
    pub state: PersistedState,
    /// Set when `state.json` was there and could not be read. `state` is
    /// then the default one.
    pub unreadable: Option<UnreadableStateFile>,
}

/// A `state.json` that was there and could not be read, and what was done
/// with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableStateFile {
    /// Where `state.json` is.
    pub path: PathBuf,
    pub why: WhyUnreadable,
    pub kept: KeptAside,
}

/// Why the file could not be read. No variant holds a byte of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhyUnreadable {
    /// The system did not give its bytes (a directory, no permission). The
    /// text is the system's reason.
    NotRead(String),
    /// Its bytes are not UTF-8 text from this byte offset on.
    NotText { valid_up_to: usize },
    /// Its text is not a state file: the line and column where serde_json
    /// stopped, and the kind of stop.
    NotParsed {
        line: usize,
        column: usize,
        stop: ParseStop,
    },
}

/// The kind of place where the parse of the text stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseStop {
    /// The text there is not JSON.
    NotJson,
    /// The text ends before the JSON does.
    EndsEarly,
    /// The text is JSON, and the value there is not one this build reads.
    UnknownValue,
}

/// What became of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptAside {
    /// It was renamed, in its directory, to this path.
    MovedTo(PathBuf),
    /// It could not be renamed and is where it was. The text is the reason.
    /// This run saves nothing to it.
    NotMoved(String),
}

impl WhyUnreadable {
    fn not_parsed(error: &serde_json::Error) -> Self {
        let stop = match error.classify() {
            serde_json::error::Category::Eof => ParseStop::EndsEarly,
            serde_json::error::Category::Data => ParseStop::UnknownValue,
            // serde_json has no I/O error for a text it is given whole.
            serde_json::error::Category::Syntax | serde_json::error::Category::Io => {
                ParseStop::NotJson
            }
        };
        Self::NotParsed {
            line: error.line(),
            column: error.column(),
            stop,
        }
    }

    /// One sentence for the operator. serde_json's own message is never
    /// used: it can quote the file.
    fn sentence(&self) -> String {
        match self {
            Self::NotRead(reason) => format!("It could not be read: {reason}."),
            Self::NotText { valid_up_to } => {
                format!("It is not UTF-8 text from byte offset {valid_up_to} on.")
            }
            Self::NotParsed { line, column, stop } => {
                let what = match stop {
                    ParseStop::NotJson => "the text there is not JSON",
                    ParseStop::EndsEarly => "the text ends before the JSON does",
                    ParseStop::UnknownValue => "the value there is not one this build reads",
                };
                format!("It stops parsing at line {line}, column {column}: {what}.")
            }
        }
    }
}

impl UnreadableStateFile {
    /// What the operator is told when the terminal starts: a report of four
    /// lines. The top bar shows the first and the notification list all of
    /// them. The last line is a path alone: of the file kept aside, or of
    /// the file that stays where it is.
    pub fn notice(&self) -> String {
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let why = self.why.sentence();
        match &self.kept {
            KeptAside::MovedTo(aside) => format!(
                "{name} could not be read: starting with the defaults\n\
                 {why}\n\
                 It was moved aside as it was, and the terminal never deletes it:\n\
                 {}",
                aside.display()
            ),
            KeptAside::NotMoved(reason) => format!(
                "{name} could not be read: starting with the defaults, \
                 and nothing is saved to it in this run\n\
                 {why}\n\
                 It could not be moved aside ({reason}), so it stays where it is, as it is:\n\
                 {}",
                self.path.display()
            ),
        }
    }
}

/// The state files this run does not write. A path is here while the file at
/// it could not be read and could not be moved aside.
static SAVES_HELD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn hold_saves(path: &Path, held: bool) {
    let mut paths = SAVES_HELD.lock().unwrap_or_else(PoisonError::into_inner);
    paths.retain(|kept| kept != path);
    if held {
        paths.push(path.to_path_buf());
    }
}

/// Whether this run saves nothing to the state file at `path`.
pub(super) fn saves_are_held(path: &Path) -> bool {
    SAVES_HELD
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|kept| kept == path)
}

/// What a start finds at the state file's path.
enum Found {
    /// No file: a first start.
    Nothing,
    State(Box<PersistedState>),
    Unreadable(WhyUnreadable),
}

fn find(path: &Path) -> Found {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Found::Nothing,
        Err(error) => return Found::Unreadable(WhyUnreadable::NotRead(error.to_string())),
    };
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            return Found::Unreadable(WhyUnreadable::NotText {
                valid_up_to: error.utf8_error().valid_up_to(),
            });
        }
    };
    match serde_json::from_str(&text) {
        Ok(state) => Found::State(Box::new(state)),
        Err(error) => Found::Unreadable(WhyUnreadable::not_parsed(&error)),
    }
}

/// How many names one second has for files kept aside.
const NAMES_PER_SECOND: u32 = 8;

/// The `number`th name of the file at `path` kept aside at `now`, beside it:
/// `state.json.unreadable-20261225T180000Z`, then the same with `-2` to `-8`.
fn name_aside(path: &Path, now: DateTime<Utc>, number: u32) -> PathBuf {
    let mut name = path.file_name().map(OsString::from).unwrap_or_default();
    name.push(format!(".unreadable-{}", now.format("%Y%m%dT%H%M%SZ")));
    if number > 1 {
        name.push(format!("-{number}"));
    }
    path.with_file_name(name)
}

/// Rename the file at `path` to the first of its names of `now` that nothing
/// has. A name that is taken is never written over.
fn move_aside(
    path: &Path,
    now: DateTime<Utc>,
    rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
) -> KeptAside {
    let free = (1..=NAMES_PER_SECOND)
        .map(|number| name_aside(path, now, number))
        .find(|name| name.symlink_metadata().is_err());
    let Some(aside) = free else {
        return KeptAside::NotMoved(format!(
            "its {NAMES_PER_SECOND} names for this second are taken"
        ));
    };
    match rename(path, &aside) {
        Ok(()) => KeptAside::MovedTo(aside),
        Err(error) => KeptAside::NotMoved(error.to_string()),
    }
}

/// Read the state file at `path` as a start does. A file that cannot be read
/// is renamed with `rename` before this returns, so before anything saves.
/// When that fails, saves to `path` are held from here on.
pub(super) fn load_from(
    path: &Path,
    now: DateTime<Utc>,
    rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
) -> LoadedState {
    let why = match find(path) {
        Found::Nothing => {
            hold_saves(path, false);
            return LoadedState::default();
        }
        Found::State(state) => {
            hold_saves(path, false);
            return LoadedState {
                state: *state,
                unreadable: None,
            };
        }
        Found::Unreadable(why) => why,
    };
    let kept = move_aside(path, now, rename);
    hold_saves(path, matches!(kept, KeptAside::NotMoved(_)));
    let unreadable = UnreadableStateFile {
        path: path.to_path_buf(),
        why,
        kept,
    };
    tracing::warn!("{}", unreadable.notice().replace('\n', " "));
    LoadedState {
        state: PersistedState::default(),
        unreadable: Some(unreadable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::client::DaemonClient;
    use chrono::TimeZone;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    /// Line 2 is `  oops`: serde_json stops at its `o`, column 3.
    const BAD_JSON: &[u8] =
        b"{\"sort_order\": \"FreshestFirst\", \"file_explorer_width\": 31,\n  oops\n}\n";

    fn state_path() -> PathBuf {
        PersistedState::state_path()
    }

    fn client() -> DaemonClient {
        DaemonClient::new(PathBuf::from("/nonexistent/unreadable-state-test.sock"))
    }

    fn at_six() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 25, 18, 0, 0)
            .single()
            .expect("a time")
    }

    /// The files kept aside beside the state file, sorted.
    fn kept_aside() -> Vec<PathBuf> {
        let path = state_path();
        let directory = path.parent().expect("the state directory");
        let mut kept: Vec<PathBuf> = std::fs::read_dir(directory)
            .expect("the state directory is read")
            .map(|entry| entry.expect("an entry").path())
            .filter(|entry| {
                entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("state.json.unreadable-"))
            })
            .collect();
        kept.sort();
        kept
    }

    fn notices(app: &App) -> Vec<String> {
        app.notifications
            .iter()
            .chain(app.notification_history.iter())
            .map(|notice| notice.message.clone())
            .collect()
    }

    /// The whole screen after the render tick and one draw, a string per row.
    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let _pinned = crate::ui::theme::pin_theme_state();
        app.dismiss_notices_of_a_left_screen();
        app.expire_notifications();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("a test terminal");
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .expect("a draw");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    /// What the notification list shows between its borders, a string per
    /// row without the blanks at either end.
    fn notification_list(rows: &[String]) -> Vec<String> {
        let (top, title_at) = rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| Some((y, row.find(" Notifications ")?)))
            .expect("the list's title");
        let left = rows[top][..title_at].chars().count() - 1;
        let right = left + 77;
        rows[top + 1..]
            .iter()
            .take_while(|row| row.chars().nth(left) == Some('│'))
            .map(|row| {
                let cells: String = row.chars().skip(left + 1).take(right - left - 1).collect();
                cells.trim().to_owned()
            })
            .collect()
    }

    async fn open_the_notification_list(app: &mut App) {
        for key in [' ', 'n'] {
            crate::event::step_once(app, KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))
                .await;
        }
        assert!(
            matches!(
                app.overlay,
                crate::types::OverlayState::NotificationBrowser { .. }
            ),
            "Space n opens the notification list"
        );
    }

    /// The top bar is the screen's first row: it shows a report by its first
    /// line and the key that opens the rest.
    fn assert_the_bar_shows(rows: &[String], text: &str) {
        assert!(rows[0].contains(text), "{text:?} in {:?}", rows[0]);
    }

    /// The list wraps a line wider than its rows at words and breaks a path
    /// wider than its rows anywhere. So each line is looked for in the rows
    /// joined by one blank, and the path in the rows joined by nothing.
    fn assert_the_list_shows(list: &[String], lines: &[&str], path: &Path) {
        let spaced = list.join(" ");
        for line in lines {
            assert!(spaced.contains(line), "{line:?} in {list:#?}");
        }
        let path = path.display().to_string();
        assert!(list.concat().contains(&path), "{path} in {list:#?}");
    }

    #[tokio::test]
    async fn a_state_file_of_bad_json_is_moved_aside_and_the_start_says_where() {
        // Held from before the start to the last draw: the notice lives ten
        // seconds, and no draw waits for another test's theme meanwhile.
        let _pinned = crate::ui::theme::pin_theme_state();
        let path = state_path();
        std::fs::write(&path, BAD_JSON).expect("the bad file is written");

        let mut app = App::new(client());

        let kept = kept_aside();
        assert_eq!(kept.len(), 1, "{kept:?}");
        let aside = kept[0].clone();
        let stamp = aside
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("state.json.unreadable-"))
            .expect("the name says what the file is")
            .to_owned();
        assert_eq!(stamp.len(), "20261225T180000Z".len(), "{stamp}");
        assert!(
            chrono::NaiveDateTime::parse_from_str(&stamp, "%Y%m%dT%H%M%SZ").is_ok(),
            "{stamp} is a UTC time"
        );
        assert_eq!(std::fs::read(&aside).expect("the kept file"), BAD_JSON);
        assert!(!path.exists(), "state.json was renamed, not copied");

        let notice = format!(
            "state.json could not be read: starting with the defaults\n\
             It stops parsing at line 2, column 3: the text there is not JSON.\n\
             It was moved aside as it was, and the terminal never deletes it:\n\
             {}",
            aside.display()
        );
        assert_eq!(notices(&app), [notice]);

        assert_eq!(app.settings.sort_order, crate::app::SortOrder::StalestFirst);
        assert_eq!(app.file_explorer_width, None);
        assert_eq!(
            serde_json::to_value(&app.settings).expect("settings"),
            serde_json::to_value(crate::settings::UserSettings::default()).expect("defaults"),
        );

        assert_the_bar_shows(
            &screen(&mut app, 160, 40),
            "state.json could not be read: starting with the defaults · Space n: more",
        );
        open_the_notification_list(&mut app).await;
        assert_the_list_shows(
            &notification_list(&screen(&mut app, 160, 40)),
            &[
                "state.json could not be read: starting with the defaults",
                "It stops parsing at line 2, column 3: the text there is not JSON.",
                "It was moved aside as it was, and the terminal never deletes it:",
            ],
            &aside,
        );

        app.file_explorer_width = Some(44);
        PersistedState::capture(&app).save();
        let saved = std::fs::read_to_string(&path).expect("state.json is new");
        let saved: PersistedState = serde_json::from_str(&saved).expect("it parses");
        assert_eq!(saved.file_explorer_width, Some(44));
        assert_eq!(std::fs::read(&aside).expect("the kept file"), BAD_JSON);

        let next = App::new(client());
        assert_eq!(next.file_explorer_width, Some(44));
        assert_eq!(notices(&next), Vec::<String>::new());
        assert_eq!(kept_aside(), [aside]);
    }

    #[test]
    fn a_first_start_with_no_state_file_says_nothing_and_keeps_nothing_aside() {
        let path = state_path();
        assert!(!path.exists());

        let app = App::new(client());

        assert_eq!(notices(&app), Vec::<String>::new());
        assert_eq!(kept_aside(), Vec::<PathBuf>::new());
        assert_eq!(app.file_explorer_width, None);
        assert!(!saves_are_held(&path));
    }

    #[test]
    fn a_state_file_that_parses_is_loaded_and_says_nothing() {
        let path = state_path();
        let good = "{\"sort_order\": \"FreshestFirst\", \"file_explorer_width\": 31}";
        std::fs::write(&path, good).expect("the good file is written");

        let app = App::new(client());

        assert_eq!(app.file_explorer_width, Some(31));
        assert_eq!(
            app.settings.sort_order,
            crate::app::SortOrder::FreshestFirst
        );
        assert_eq!(notices(&app), Vec::<String>::new());
        assert_eq!(kept_aside(), Vec::<PathBuf>::new());
        assert_eq!(std::fs::read_to_string(&path).expect("state.json"), good);
    }

    #[tokio::test]
    async fn a_state_file_that_cannot_be_moved_aside_stays_and_nothing_is_saved_to_it() {
        let _pinned = crate::ui::theme::pin_theme_state();
        let path = state_path();
        std::fs::write(&path, BAD_JSON).expect("the bad file is written");
        let refused = |_: &Path, _: &Path| -> std::io::Result<()> {
            Err(std::io::Error::other("the directory takes no new name"))
        };

        let mut app = App::starting_with(client(), load_from(&path, Utc::now(), &refused));

        let notice = format!(
            "state.json could not be read: starting with the defaults, \
             and nothing is saved to it in this run\n\
             It stops parsing at line 2, column 3: the text there is not JSON.\n\
             It could not be moved aside (the directory takes no new name), \
             so it stays where it is, as it is:\n\
             {}",
            path.display()
        );
        assert_eq!(notices(&app), [notice]);
        assert_eq!(app.file_explorer_width, None);
        assert_eq!(app.settings.sort_order, crate::app::SortOrder::StalestFirst);

        assert_the_bar_shows(
            &screen(&mut app, 200, 40),
            "state.json could not be read: starting with the defaults, \
             and nothing is saved to it in this run · Space n: more",
        );
        open_the_notification_list(&mut app).await;
        assert_the_list_shows(
            &notification_list(&screen(&mut app, 200, 40)),
            &[
                "state.json could not be read: starting with the defaults, \
                 and nothing is saved to it in this run",
                "It stops parsing at line 2, column 3: the text there is not JSON.",
                "It could not be moved aside (the directory takes no new name), \
                 so it stays where it is, as it is:",
            ],
            &path,
        );

        app.file_explorer_width = Some(44);
        PersistedState::capture(&app).save();
        PersistedState::default().save();
        assert_eq!(std::fs::read(&path).expect("state.json"), BAD_JSON);
        assert_eq!(kept_aside(), Vec::<PathBuf>::new());

        // The next start can rename it: the file is kept aside and that run
        // saves again.
        let next = App::new(client());
        let kept = kept_aside();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(std::fs::read(&kept[0]).expect("the kept file"), BAD_JSON);
        PersistedState::capture(&next).save();
        let saved = std::fs::read_to_string(&path).expect("state.json is new");
        assert!(serde_json::from_str::<PersistedState>(&saved).is_ok());
    }

    #[test]
    fn bytes_that_are_not_text_and_a_directory_are_kept_aside_with_the_reason() {
        let path = state_path();
        let rename = |from: &Path, to: &Path| std::fs::rename(from, to);

        let not_text = [b'{', 0xff, b'}'];
        std::fs::write(&path, not_text).expect("the file is written");
        let loaded = load_from(&path, at_six(), &rename);
        let first = path.with_file_name("state.json.unreadable-20261225T180000Z");
        assert_eq!(
            loaded.unreadable.expect("it was unreadable").notice(),
            format!(
                "state.json could not be read: starting with the defaults\n\
                 It is not UTF-8 text from byte offset 1 on.\n\
                 It was moved aside as it was, and the terminal never deletes it:\n\
                 {}",
                first.display()
            )
        );
        assert_eq!(std::fs::read(&first).expect("the kept file"), not_text);
        assert!(!path.exists());

        std::fs::create_dir(&path).expect("a directory in the file's place");
        std::fs::write(path.join("inside"), "kept").expect("a file inside it");
        let loaded = load_from(&path, at_six(), &rename);
        let second = path.with_file_name("state.json.unreadable-20261225T180000Z-2");
        assert_eq!(
            loaded.unreadable.expect("it was unreadable").notice(),
            format!(
                "state.json could not be read: starting with the defaults\n\
                 It could not be read: Is a directory (os error 21).\n\
                 It was moved aside as it was, and the terminal never deletes it:\n\
                 {}",
                second.display()
            )
        );
        assert_eq!(
            std::fs::read_to_string(second.join("inside")).expect("the file inside"),
            "kept"
        );
        assert_eq!(
            std::fs::read(&first).expect("the first kept file"),
            not_text
        );
        assert!(!path.exists());
        assert!(!saves_are_held(&path));
    }

    #[test]
    fn a_taken_name_is_never_written_over_and_with_none_free_the_file_stays() {
        let path = state_path();
        let rename = |from: &Path, to: &Path| std::fs::rename(from, to);
        let name = |number: u32| name_aside(&path, at_six(), number);

        for number in 1..=NAMES_PER_SECOND {
            let content = format!("not JSON, file {number}");
            std::fs::write(&path, &content).expect("the file is written");
            let loaded = load_from(&path, at_six(), &rename);
            assert_eq!(
                loaded.unreadable.expect("it was unreadable").kept,
                KeptAside::MovedTo(name(number))
            );
        }
        assert_eq!(
            name(1).file_name().and_then(|name| name.to_str()),
            Some("state.json.unreadable-20261225T180000Z")
        );
        assert_eq!(
            name(8).file_name().and_then(|name| name.to_str()),
            Some("state.json.unreadable-20261225T180000Z-8")
        );
        for number in 1..=NAMES_PER_SECOND {
            assert_eq!(
                std::fs::read_to_string(name(number)).expect("a kept file"),
                format!("not JSON, file {number}")
            );
        }

        std::fs::write(&path, "not JSON, file 9").expect("the file is written");
        let loaded = load_from(&path, at_six(), &rename);
        let unreadable = loaded.unreadable.expect("it was unreadable");
        assert_eq!(
            unreadable.kept,
            KeptAside::NotMoved("its 8 names for this second are taken".to_owned())
        );
        assert!(saves_are_held(&path));
        PersistedState::default().save();
        assert_eq!(
            std::fs::read_to_string(&path).expect("state.json"),
            "not JSON, file 9"
        );
        assert_eq!(kept_aside().len(), 8);
    }

    #[test]
    fn each_kind_of_stop_has_its_sentence_and_none_quotes_the_file() {
        let stop_of = |text: &str| {
            let error = serde_json::from_str::<PersistedState>(text).expect_err("it is refused");
            (WhyUnreadable::not_parsed(&error), error)
        };

        let (why, _) = stop_of("{\"file_explorer_width\": 31,\n  oops\n}");
        assert_eq!(
            why,
            WhyUnreadable::NotParsed {
                line: 2,
                column: 3,
                stop: ParseStop::NotJson
            }
        );
        assert_eq!(
            why.sentence(),
            "It stops parsing at line 2, column 3: the text there is not JSON."
        );

        let (why, error) = stop_of("{\"file_explorer_width\": 31");
        assert_eq!(
            why.sentence(),
            format!(
                "It stops parsing at line 1, column {}: the text ends before the JSON does.",
                error.column()
            )
        );

        // serde_json's own message quotes the value; the sentence does not.
        let (why, error) = stop_of("{\"file_explorer_width\": \"a-width-in-words\"}");
        assert!(error.to_string().contains("a-width-in-words"), "{error}");
        assert_eq!(
            why.sentence(),
            format!(
                "It stops parsing at line 1, column {}: \
                 the value there is not one this build reads.",
                error.column()
            )
        );

        assert_eq!(
            WhyUnreadable::NotRead("Permission denied (os error 13)".to_owned()).sentence(),
            "It could not be read: Permission denied (os error 13)."
        );
    }
}
