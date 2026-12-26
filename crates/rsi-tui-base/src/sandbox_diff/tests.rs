//! The Sandbox Diff reader against real temporary repositories.

use super::*;

const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const EXPECTED_REF: &str = "refs/heads/seed/11111111-2222-4333-8444-555555555555";

fn session() -> Uuid {
    Uuid::parse_str(SESSION).expect("uuid")
}

/// A full commit id that names no commit of any fixture.
const SOME_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// The fetch every offered command starts with, for paths already quoted.
fn fetch_of(project: &str, sandbox: &str) -> String {
    format!(
        "git -C {project} fetch --upload-pack='git --no-lazy-fetch upload-pack' {sandbox} {EXPECTED_REF}"
    )
}

#[test]
fn the_commands_quote_both_paths_and_carry_only_the_session_ref_and_the_commit() {
    let project = Path::new("/home/op/my project/it's $HOME");
    let sandbox = Path::new("/var/seed/-rf/sandboxes/11111111");
    let commands = bring_back_commands(session(), project, sandbox, SOME_COMMIT);
    let quoted = "'/home/op/my project/it'\\''s $HOME'";
    let fetch = fetch_of(quoted, "'/var/seed/-rf/sandboxes/11111111'");
    assert_eq!(commands.refusal, None);
    assert_eq!(commands.pinned, SOME_COMMIT);
    assert_eq!(
        commands.inspect,
        format!("{fetch} && git -C {quoted} diff HEAD..{SOME_COMMIT}")
    );
    assert_eq!(
        commands.bring_in,
        format!("{fetch} && git -C {quoted} merge --ff-only {SOME_COMMIT}")
    );
    assert_eq!(
        commands.cherry_pick,
        format!("{fetch} && git -C {quoted} cherry-pick HEAD..{SOME_COMMIT}")
    );
}

#[test]
fn a_commit_id_that_is_not_a_full_lowercase_id_gets_no_command() {
    let cases = [
        "",
        "HEAD",
        "FETCH_HEAD",
        "0123456",
        "0123456789ABCDEF0123456789ABCDEF01234567",
        "0123456789abcdef0123456789abcdef0123456",
        "0123456789abcdef0123456789abcdef012345678",
        "$(touch /tmp/y)3456789abcdef0123456789abcdef01",
        "0123456789abcdef0123456789abcdef0123456;",
        "0123456789abcdef0123456789abcdef01234567\n",
    ];
    for head in cases {
        let commands = bring_back_commands(
            session(),
            Path::new("/srv/project"),
            Path::new("/srv/sandbox"),
            head,
        );
        assert_eq!(
            commands.refusal.as_deref(),
            Some("No command is offered: the commit to bring is not a full commit id."),
            "{head:?}"
        );
        assert_eq!(
            (
                commands.pinned.as_str(),
                commands.inspect.as_str(),
                commands.bring_in.as_str(),
                commands.cherry_pick.as_str()
            ),
            ("", "", "", ""),
            "{head:?}"
        );
    }
    let sha256 = "a".repeat(64);
    let commands = bring_back_commands(
        session(),
        Path::new("/srv/project"),
        Path::new("/srv/sandbox"),
        &sha256,
    );
    assert_eq!(commands.refusal, None);
    assert!(
        commands
            .bring_in
            .ends_with(&format!("merge --ff-only {sha256}"))
    );
}

#[test]
fn a_path_with_a_newline_or_nul_or_a_relative_path_gets_no_command() {
    let good = Path::new("/srv/project");
    let cases = [
        (
            Path::new("/srv/two\nlines"),
            "No command is offered: The sandbox `/srv/two^Jlines` holds a control character (a newline, NUL or another), so it cannot be written as a safe command.",
        ),
        (
            Path::new("/srv/nul\0here"),
            "No command is offered: The sandbox `/srv/nul^@here` holds a control character (a newline, NUL or another), so it cannot be written as a safe command.",
        ),
        (
            Path::new("-rf"),
            "No command is offered: The sandbox `-rf` is not an absolute path.",
        ),
    ];
    for (sandbox, line) in cases {
        let commands = bring_back_commands(session(), good, sandbox, SOME_COMMIT);
        assert_eq!(commands.refusal.as_deref(), Some(line));
        assert_eq!(
            (
                commands.pinned.as_str(),
                commands.inspect.as_str(),
                commands.bring_in.as_str(),
                commands.cherry_pick.as_str()
            ),
            ("", "", "", "")
        );
    }
    let commands = bring_back_commands(session(), Path::new("relative/project"), good, SOME_COMMIT);
    assert_eq!(
        commands.refusal.as_deref(),
        Some(
            "No command is offered: The project checkout `relative/project` is not an absolute path."
        )
    );
}

#[test]
fn control_characters_and_reordering_marks_are_spelled_out() {
    assert_eq!(visible("plain text"), "plain text");
    assert_eq!(visible("a\tb"), "a    b");
    assert_eq!(visible("\u{1b}[2J\u{1b}[H"), "^[[2J^[[H");
    assert_eq!(visible("one\rtwo\nthree"), "one^Mtwo^Jthree");
    assert_eq!(visible("del\u{7f}"), "del^?");
    assert_eq!(visible("c1\u{9b}31m"), "c1<U+009B>31m");
    assert_eq!(visible("rtl\u{202e}txt"), "rtl<U+202E>txt");
    assert_eq!(visible("sep\u{2028}line"), "sep<U+2028>line");
}

/// A reading that offers the commands of `/p` and `/s`, the cherry-pick
/// command among them only when the project `moved_on`.
fn reading_with_commands(moved_on: bool) -> SandboxReading {
    SandboxReading {
        head: Some(SOME_COMMIT.to_string()),
        project_moved_on: moved_on,
        bring_back: bring_back_commands(session(), Path::new("/p"), Path::new("/s"), SOME_COMMIT),
        ..SandboxReading::default()
    }
}

fn view_with_commands(moved_on: bool) -> SandboxDiffView {
    let request = SandboxDiffRequest {
        session_id: session(),
        sandbox_root: Some(PathBuf::from("/s")),
        working_dir: PathBuf::from("/p"),
    };
    let mut view = SandboxDiffView::reading(request, 1);
    view.take(reading_with_commands(moved_on));
    view
}

fn selected_name(view: &SandboxDiffView) -> Option<&'static str> {
    view.selected_command().map(|(name, _)| name)
}

/// The row the view marks as selected.
fn marked_row(view: &SandboxDiffView) -> Option<String> {
    view.rows()
        .into_iter()
        .find(|row| row.kind == RowKind::SelectedCommand)
        .map(|row| row.text)
}

#[test]
fn tab_and_shift_tab_walk_the_commands_both_ways_and_ask_for_the_selected_one() {
    let mut view = view_with_commands(true);
    assert_eq!(selected_name(&view), Some("inspect"));
    assert!(!view.show_selected, "opening asks for nothing");

    let mut forward = Vec::new();
    for _ in 0..3 {
        view.select_next();
        assert!(view.show_selected);
        forward.push(selected_name(&view));
    }
    assert_eq!(
        forward,
        [Some("bring in"), Some("cherry-pick"), Some("inspect")]
    );

    let mut backward = Vec::new();
    for _ in 0..3 {
        view.select_previous();
        assert!(view.show_selected);
        backward.push(selected_name(&view));
    }
    assert_eq!(
        backward,
        [Some("cherry-pick"), Some("bring in"), Some("inspect")]
    );

    view.select_previous();
    let command = view.selected_command().expect("a command").1.to_string();
    assert_eq!(marked_row(&view), Some(format!("> cherry-pick: {command}")));
    assert!(
        view.rows().iter().any(|row| row.text
            == "  Tab and Shift-Tab select a command and y copies it. Nothing runs from this view."),
        "{:#?}",
        view.rows()
    );
}

#[test]
fn a_view_without_a_command_has_nothing_to_select() {
    let request = SandboxDiffRequest {
        session_id: session(),
        sandbox_root: None,
        working_dir: PathBuf::from("/p"),
    };
    let mut reading = SandboxDiffView::reading(request.clone(), 1);
    let mut refused = SandboxDiffView::reading(request, 1);
    refused.take(SandboxReading {
        refusal: Some("no sandbox".to_string()),
        bring_back: BringBack {
            refusal: Some("No command is offered: there is no sandbox to fetch from.".to_string()),
            ..BringBack::default()
        },
        ..SandboxReading::default()
    });
    for view in [&mut reading, &mut refused] {
        let rows = view.rows();
        view.select_next();
        view.select_previous();
        assert_eq!(view.selected, 0);
        assert!(!view.show_selected);
        assert_eq!(view.rows(), rows);
        assert_eq!(view.settle_scroll(0, 19, None), 0);
    }
}

#[test]
fn the_draw_moves_the_scroll_only_as_far_as_shows_the_selected_command() {
    let cases = [
        ("on the screen already", 10, (12, 5), 10),
        ("its last row is the last row of the body", 10, (24, 5), 10),
        ("its end is below the body", 10, (27, 5), 13),
        ("all of it is below the body", 0, (40, 5), 26),
        ("its first row is above the body", 10, (8, 5), 8),
        ("all of it is above the body", 30, (3, 5), 3),
        ("as tall as the body", 10, (27, 19), 27),
        ("taller than the body", 10, (27, 30), 27),
        ("taller than the body and above it", 40, (27, 30), 27),
    ];
    for (what, scroll, selected, expected) in cases {
        let mut view = view_with_commands(true);
        view.scroll = scroll;
        view.select_next();
        assert_eq!(
            view.settle_scroll(100, 19, Some(selected)),
            expected,
            "{what}"
        );
        assert_eq!(view.scroll, expected, "{what}");
        assert!(
            view.show_selected,
            "{what}: the view goes on showing its command"
        );
        assert_eq!(
            view.settle_scroll(100, 19, Some(selected)),
            expected,
            "{what}: the next draw of the same rows moves nothing"
        );
    }

    let mut view = view_with_commands(true);
    view.scroll = 10;
    assert_eq!(
        view.settle_scroll(100, 19, Some((40, 5))),
        10,
        "no key asked"
    );
    view.select_next();
    assert_eq!(
        view.settle_scroll(20, 19, Some((36, 3))),
        20,
        "never past the last page"
    );
    view.scroll = 50;
    assert_eq!(view.settle_scroll(20, 19, None), 20);
    assert_eq!(view.scroll, 20, "a scroll past the last page is bounded");
}

#[test]
fn a_scroll_key_after_a_selecting_key_is_the_one_the_draw_follows() {
    let mut view = view_with_commands(true);
    view.max_scroll
        .store(100, std::sync::atomic::Ordering::Relaxed);
    view.select_next();
    view.scroll_by(3);
    assert!(!view.show_selected);
    assert_eq!(view.settle_scroll(100, 19, Some((40, 5))), 3);

    view.select_previous();
    view.scroll_to_top();
    assert!(!view.show_selected);
    assert_eq!(view.settle_scroll(100, 19, Some((40, 5))), 0);
    assert_eq!(selected_name(&view), Some("inspect"));
}

/// #1380, lane 15: the numbers a draw hands over are those of its own width
/// and height, so a draw at another size is a draw with other numbers.
#[test]
fn a_draw_at_another_size_shows_the_selected_command_again_until_a_key_scrolls() {
    let mut view = view_with_commands(true);
    view.max_scroll
        .store(100, std::sync::atomic::Ordering::Relaxed);

    // Never asked: whatever the size, the view stays where it is.
    view.scroll = 10;
    assert_eq!(view.settle_scroll(100, 25, Some((60, 4))), 10);
    assert_eq!(view.settle_scroll(120, 19, Some((70, 5))), 10);
    assert_eq!(view.settle_scroll(120, 7, Some((70, 5))), 10);

    view.scroll = 0;
    view.select_next();
    assert_eq!(
        view.settle_scroll(100, 25, Some((29, 4))),
        8,
        "the draw after the key: the last row of the command is the last of the body"
    );
    assert_eq!(
        view.settle_scroll(120, 19, Some((32, 5))),
        18,
        "a narrower and shorter draw wraps the rows anew, and shows the command again"
    );
    assert_eq!(
        view.settle_scroll(100, 25, Some((29, 4))),
        18,
        "the first size again: the command is whole on the screen, so nothing moves"
    );
    assert_eq!(
        view.settle_scroll(112, 7, Some((29, 4))),
        26,
        "a shorter draw of the same width"
    );
    assert_eq!(
        view.settle_scroll(114, 3, Some((29, 4))),
        29,
        "a body with fewer rows than the command shows it from its first row"
    );
    assert!(view.show_selected);

    view.scroll_by(1);
    assert!(!view.show_selected, "a key that scrolls ends it");
    assert_eq!(view.scroll, 30);
    assert_eq!(
        view.settle_scroll(100, 25, Some((29, 4))),
        30,
        "the first row of the command is above the screen, and the view is not pulled back"
    );
    assert_eq!(view.settle_scroll(120, 19, Some((70, 5))), 30);

    view.select_previous();
    assert_eq!(selected_name(&view), Some("inspect"));
    assert_eq!(
        view.settle_scroll(120, 19, Some((10, 5))),
        10,
        "a key that selects asks again"
    );

    // Reading again is no key that scrolls: the result is drawn with the
    // selected command on the screen, wherever the result put it.
    view.read_again(2);
    assert_eq!(view.settle_scroll(0, 19, None), 0);
    assert_eq!(view.scroll, 10, "the place is kept while reading");
    view.take(reading_with_commands(true));
    assert_eq!(
        view.settle_scroll(120, 19, Some((40, 5))),
        26,
        "the result has the command further down, and the draw shows it"
    );
    view.scroll_to_top();
    view.read_again(3);
    view.take(reading_with_commands(true));
    assert_eq!(
        view.settle_scroll(120, 19, Some((40, 5))),
        0,
        "after a key that scrolled, the result is drawn where the view stood"
    );
}

#[test]
fn a_read_again_keeps_the_selected_command_and_the_scroll_for_its_result() {
    let mut view = view_with_commands(true);
    view.max_scroll
        .store(100, std::sync::atomic::Ordering::Relaxed);
    view.select_next();
    view.select_next();
    assert_eq!(view.settle_scroll(100, 19, Some((40, 5))), 26);

    view.read_again(2);
    assert_eq!(view.opening, 2);
    assert!(view.reading.is_none());
    assert_eq!(
        view.rows().last().map(|row| row.text.clone()),
        Some(format!("  {READING_LINE}"))
    );
    assert_eq!(
        view.settle_scroll(0, 19, None),
        0,
        "the reading line is drawn from the top"
    );
    view.scroll_by(-5);
    view.scroll_to_top();
    view.select_next();
    assert_eq!((view.scroll, view.selected), (26, 2), "the place is kept");

    view.take(reading_with_commands(true));
    assert_eq!(selected_name(&view), Some("cherry-pick"));
    assert_eq!(
        view.settle_scroll(100, 19, Some((40, 5))),
        26,
        "the result is drawn where the view stood: the command is whole there"
    );

    view.read_again(3);
    view.take(reading_with_commands(false));
    assert_eq!(
        selected_name(&view),
        Some("inspect"),
        "the result no longer offers cherry-pick"
    );
    assert_eq!(
        view.settle_scroll(4, 19, None),
        4,
        "a shorter result is drawn from its last page"
    );
}

#[cfg(unix)]
mod repositories {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    /// No roots, and the platform temp dir is not an old home even when this
    /// test job runs inside an old harness sandbox: the take-off lane 7's
    /// `draw_stats` tests make, and the one `old_harness_property` makes for a
    /// test build.
    fn no_property() -> Property {
        Property::none().without_what_holds(&[std::env::temp_dir()])
    }

    /// Git for building a fixture: no system or user config, a fixed author.
    fn git_command(dir: &Path) -> Command {
        let mut command = Command::new("git");
        command
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        command
    }

    /// What one command line gave in an operator's shell.
    struct Shell {
        ok: bool,
        stdout: String,
        stderr: String,
    }

    /// Runs `line` as an operator pastes it: one line given to `sh -c`, in a
    /// directory that is neither the project nor the sandbox. The shell has
    /// no git variable of this process, no system or user config and a fixed
    /// author, then `env`.
    fn in_a_shell_with(fixture: &Fixture, line: &str, env: &[(&str, &str)]) -> Shell {
        let mut shell = Command::new("sh");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                shell.env_remove(name);
            }
        }
        let output = shell
            .current_dir(fixture.dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .envs(env.iter().copied())
            .arg("-c")
            .arg(line)
            .stdin(Stdio::null())
            .output()
            .expect("sh starts");
        Shell {
            ok: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn in_a_shell(fixture: &Fixture, line: &str) -> Shell {
        in_a_shell_with(fixture, line, &[])
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = git_command(dir).args(args).output().expect("git starts");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// What one run of plain git gave: its arguments, how it ended, and what
    /// it wrote to stderr (for a run on a terminal, what the terminal got).
    struct PlainGit {
        args: Vec<String>,
        ended: String,
        stderr: String,
    }

    /// Plain git as an operator would run it in the repository, with the
    /// repository's own config in force. How it ended fails no test by
    /// itself: a control only has to start the program the config names, and
    /// a control whose program did not start says how its git ended.
    fn plain_git(dir: &Path, args: &[&str]) -> PlainGit {
        let shown = args.iter().map(|arg| arg.to_string()).collect();
        match git_command(dir).args(args).output() {
            Ok(output) => PlainGit {
                args: shown,
                ended: output.status.to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            },
            Err(error) => PlainGit {
                args: shown,
                ended: format!("git did not start: {error}"),
                stderr: String::new(),
            },
        }
    }

    /// Most bytes of git's stderr that a failing control shows.
    const STDERR_SHOWN: usize = 2000;

    /// What a run of plain git did: the marker programs that started, git's
    /// arguments, how git ended and its stderr, cut to [`STDERR_SHOWN`]
    /// bytes.
    fn what_git_did(started: &[String], run: &PlainGit) -> String {
        let started = match started {
            [] => "nothing".to_string(),
            names => names.join(", "),
        };
        let bytes = run.stderr.len();
        let mut end = bytes.min(STDERR_SHOWN);
        while !run.stderr.is_char_boundary(end) {
            end -= 1;
        }
        let size = match end < bytes {
            true => format!("first {end} of {bytes} bytes"),
            false => format!("{bytes} bytes"),
        };
        format!(
            "programs started: {started}\ngit arguments: {}\ngit ended with: {}\ngit's stderr ({size}):\n{}",
            run.args.join(" "),
            run.ended,
            &run.stderr[..end]
        )
    }

    /// The text a control fails with when the program of `route` did not
    /// start.
    fn control_failure(route: &str, started: &[String], run: &PlainGit) -> String {
        format!(
            "control `{route}`: its program did not start.\n{}",
            what_git_did(started, run)
        )
    }

    struct Fixture {
        dir: tempfile::TempDir,
        project: PathBuf,
        sandbox: PathBuf,
    }

    impl Fixture {
        fn request(&self) -> SandboxDiffRequest {
            SandboxDiffRequest {
                session_id: session(),
                sandbox_root: Some(self.sandbox.clone()),
                working_dir: self.project.clone(),
            }
        }

        fn read(&self) -> SandboxReading {
            read_sandbox_beside(&self.request(), &ReadLimits::default(), &no_property())
        }

        fn git_dir(&self) -> PathBuf {
            self.sandbox.join(".git")
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).expect("write");
    }

    fn commit(dir: &Path, file: &str, text: &str, message: &str) -> String {
        write(&dir.join(file), text);
        git(dir, &["add", "--", file]);
        git(dir, &["commit", "-q", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// A project with one commit, and a sandbox made from it on the branch
    /// the seed gives a session.
    fn fixture() -> Fixture {
        fixture_below("")
    }

    /// [`fixture`] with the project and the sandbox in the directory `below`
    /// of the temporary one.
    fn fixture_below(below: &str) -> Fixture {
        let dir = tempfile::Builder::new()
            .prefix("seed-diff-test-")
            .tempdir()
            .expect("tempdir");
        let parent = match below {
            "" => dir.path().to_path_buf(),
            _ => dir.path().join(below),
        };
        std::fs::create_dir_all(&parent).expect("parent");
        let project = parent.join("project");
        let sandbox = parent.join("sandbox");
        std::fs::create_dir(&project).expect("project");
        git(&project, &["init", "-q", "--initial-branch=main"]);
        commit(&project, "a.txt", "one\n", "base");
        git(
            &parent,
            &["clone", "-q", "--no-hardlinks", "project", "sandbox"],
        );
        git(
            &sandbox,
            &["checkout", "-q", "-b", &format!("seed/{SESSION}")],
        );
        Fixture {
            dir,
            project,
            sandbox,
        }
    }

    /// `path` as the commands quote it. No fixture path but the one test of
    /// awkward paths holds a single quote.
    fn quoted(path: &Path) -> String {
        format!("'{}'", path.display())
    }

    /// The three commands the view offers for `fixture`, pinned to `head`.
    fn offered(fixture: &Fixture, head: &str) -> [String; 3] {
        let project = quoted(&fixture.project);
        let fetch = fetch_of(&project, &quoted(&fixture.sandbox));
        [
            format!("{fetch} && git -C {project} diff HEAD..{head}"),
            format!("{fetch} && git -C {project} merge --ff-only {head}"),
            format!("{fetch} && git -C {project} cherry-pick HEAD..{head}"),
        ]
    }

    /// The offer of a reading, in the order of [`offered`].
    fn offer_of(reading: &SandboxReading) -> [String; 3] {
        let offer = &reading.bring_back;
        [
            offer.inspect.clone(),
            offer.bring_in.clone(),
            offer.cherry_pick.clone(),
        ]
    }

    /// What `git rev-parse HEAD` says in `repository`.
    fn head_of(repository: &Path) -> String {
        git(repository, &["rev-parse", "HEAD"])
    }

    fn all_rows(part: &Part) -> String {
        part.rows.join("\n")
    }

    #[test]
    fn a_clean_sandbox_names_its_branch_and_has_nothing_to_show() {
        let fixture = fixture();
        let base = git(&fixture.project, &["rev-parse", "HEAD"]);
        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(reading.head.as_deref(), Some(base.as_str()));
        assert!(reading.branch_expected);
        assert_eq!(
            reading.branch,
            format!("seed/{SESSION} (the expected branch of this session)")
        );
        assert_eq!(
            reading.status,
            Part::explained("Nothing is uncommitted: the working tree matches the last commit.")
        );
        assert_eq!(
            reading.commits_heading,
            format!(
                "Commits ahead of the start {} (the newest commit shared with the project checkout): none",
                &base[..8]
            )
        );
        assert_eq!(
            reading.committed_diff,
            Part::explained("The session has made no commit.")
        );
        assert_eq!(reading.uncommitted_diff, Part::explained("No difference."));
        assert_eq!(
            reading.project,
            format!(
                "{} is already at the sandbox's commit {}: there is nothing to bring in.",
                fixture.project.display(),
                &base[..8]
            )
        );
        assert!(!reading.project_moved_on);
        assert_eq!(reading.bring_back.refusal, None);
        assert_eq!(reading.bring_back.pinned, base);
        assert_eq!(offer_of(&reading), offered(&fixture, &base));
    }

    #[test]
    fn a_dirty_sandbox_lists_its_files_and_shows_their_diff() {
        let fixture = fixture();
        write(&fixture.sandbox.join("a.txt"), "one\ndirty\n");
        write(&fixture.sandbox.join("new.txt"), "new\n");
        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(reading.status.rows, [" M a.txt", "?? new.txt"]);
        assert_eq!(reading.status.note, None);
        assert_eq!(
            reading.uncommitted_diff.rows[..4],
            [
                "diff --git a/a.txt b/a.txt".to_string(),
                reading.uncommitted_diff.rows[1].clone(),
                "--- a/a.txt".to_string(),
                "+++ b/a.txt".to_string(),
            ]
        );
        assert_eq!(
            reading.uncommitted_diff.rows[4..],
            ["@@ -1 +1,2 @@", " one", "+dirty"]
        );
        assert_eq!(reading.uncommitted_diff.note, None);
    }

    /// What plain git lists as uncommitted in `repository`, under the
    /// repository's own exclude file.
    fn status_by_git(repository: &Path) -> Vec<String> {
        git_command(repository)
            .args(["status", "--short", "--untracked-files=all"])
            .output()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .map(str::to_string)
                    .collect()
            })
            .expect("git starts")
    }

    #[test]
    fn a_seed_sandboxes_own_scratch_is_not_listed_and_a_file_beside_it_is() {
        let fixture = fixture();
        let sandbox = &fixture.sandbox;
        std::fs::create_dir_all(sandbox.join(".rsi-tmp")).expect("temp dir");
        std::fs::create_dir_all(sandbox.join("sub/.rsi-tmp")).expect("nested");
        write(&sandbox.join(".rsi-tmp/scratchfile"), "scratch\n");
        write(&sandbox.join(".rsi-build-env.json"), "{}\n");
        write(&sandbox.join("other.txt"), "other\n");
        write(&sandbox.join("sub/.rsi-build-env.json"), "{}\n");
        write(&sandbox.join("sub/.rsi-tmp/kept"), "kept\n");

        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(
            reading.status.rows,
            [
                "?? other.txt",
                "?? sub/.rsi-build-env.json",
                "?? sub/.rsi-tmp/kept"
            ]
        );
        assert_eq!(reading.status.note, None);

        // The control: this fixture's own exclude file has neither line, and
        // plain git lists both entries.
        assert_eq!(
            status_by_git(sandbox),
            [
                "?? .rsi-build-env.json",
                "?? .rsi-tmp/scratchfile",
                "?? other.txt",
                "?? sub/.rsi-build-env.json",
                "?? sub/.rsi-tmp/kept"
            ]
        );
    }

    #[test]
    fn the_sandboxes_own_exclude_file_hides_nothing_from_the_view() {
        let fixture = fixture();
        std::fs::create_dir_all(fixture.git_dir().join("info")).expect("info");
        write(&fixture.git_dir().join("info/exclude"), "hidden.txt\n");
        write(&fixture.sandbox.join("hidden.txt"), "hidden\n");
        assert_eq!(status_by_git(&fixture.sandbox), Vec::<String>::new());

        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(reading.status.rows, ["?? hidden.txt"]);
    }

    #[test]
    fn three_commits_ahead_are_listed_newest_first_with_their_diff() {
        let fixture = fixture();
        let base = git(&fixture.project, &["rev-parse", "HEAD"]);
        commit(&fixture.sandbox, "a.txt", "one\ntwo\n", "first change");
        commit(&fixture.sandbox, "b.txt", "three\n", "second change");
        let head = commit(
            &fixture.sandbox,
            "c.txt",
            "four\n",
            "third \u{1b}[31mchange",
        );
        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(
            reading.commits_heading,
            format!(
                "Commits ahead of the start {} (the newest commit shared with the project checkout)",
                &base[..8]
            )
        );
        let subjects: Vec<&str> = reading
            .commits
            .rows
            .iter()
            .map(|row| row.split_once(' ').expect("id and subject").1)
            .collect();
        assert_eq!(
            subjects,
            ["third ^[[31mchange", "second change", "first change"]
        );
        assert!(reading.commits.rows[0].starts_with(&head[..8]));
        assert_eq!(reading.commits.note, None);
        let diff = all_rows(&reading.committed_diff);
        for line in [
            "diff --git a/a.txt b/a.txt",
            "+two",
            "diff --git a/b.txt b/b.txt",
            "+three",
            "diff --git a/c.txt b/c.txt",
            "+four",
        ] {
            assert!(diff.contains(line), "{line:?} in\n{diff}");
        }
        assert_eq!(
            reading.project,
            format!(
                "{} is at {}, the commit the session started from: the bring-in command fast-forwards it.",
                fixture.project.display(),
                &base[..8]
            )
        );
        let view = SandboxDiffView {
            reading: Some(reading),
            ..SandboxDiffView::reading(fixture.request(), 1)
        };
        let names: Vec<&str> = view.commands().iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["inspect", "bring in"]);
    }

    #[test]
    fn a_diff_past_a_cap_is_cut_with_a_line_that_says_where() {
        let fixture = fixture();
        let long: String = (0..400).map(|n| format!("line {n}\n")).collect();
        commit(&fixture.sandbox, "long.txt", &long, "a long file");
        let by_lines = ReadLimits {
            max_diff_lines: 20,
            ..ReadLimits::default()
        };
        let reading = read_sandbox_beside(&fixture.request(), &by_lines, &no_property());
        assert_eq!(reading.committed_diff.rows.len(), 20);
        assert_eq!(
            reading.committed_diff.note.as_deref(),
            Some("--- cut at 20 lines: the diff is longer and the rest is not shown ---")
        );
        let by_bytes = ReadLimits {
            max_diff_bytes: 600,
            ..ReadLimits::default()
        };
        let reading = read_sandbox_beside(&fixture.request(), &by_bytes, &no_property());
        assert_eq!(
            reading.committed_diff.note.as_deref(),
            Some("--- cut at 600 bytes: the diff is longer and the rest is not shown ---")
        );
        let rows = &reading.committed_diff.rows;
        assert!(!rows.is_empty() && rows.len() < 400, "{}", rows.len());
        let last = rows.last().expect("a row");
        assert!(
            last.strip_prefix("+line ")
                .is_some_and(|n| n.parse::<u32>().is_ok()),
            "the cut is at the end of a whole line: {last:?}"
        );
    }

    #[test]
    fn no_sandbox_a_missing_root_and_a_plain_directory_each_say_so() {
        let fixture = fixture();
        let mut request = fixture.request();
        request.sandbox_root = None;
        let reading = read_sandbox_beside(&request, &ReadLimits::default(), &no_property());
        assert_eq!(
            reading.refusal,
            Some(format!(
                "This session has no sandbox: it runs in {} itself, so there is nothing to bring back.",
                fixture.project.display()
            ))
        );
        assert_eq!(
            reading.bring_back.refusal.as_deref(),
            Some("No command is offered: there is no sandbox to fetch from.")
        );

        let missing = fixture.dir.path().join("gone");
        request.sandbox_root = Some(missing.clone());
        let reading = read_sandbox_beside(&request, &ReadLimits::default(), &no_property());
        assert_eq!(
            reading.refusal,
            Some(format!(
                "The sandbox {} is not on disk: it was removed or never made.",
                missing.display()
            ))
        );
        assert_eq!(reading.bring_back.refusal.as_deref(), Some(NO_COMMAND));
        assert_eq!(offer_of(&reading), ["", "", ""]);

        let plain = fixture.dir.path().join("plain");
        std::fs::create_dir(&plain).expect("plain");
        request.sandbox_root = Some(plain.clone());
        let reading = read_sandbox_beside(&request, &ReadLimits::default(), &no_property());
        assert_eq!(
            reading.refusal,
            Some(format!(
                "{} is not a git repository: it has no .git directory.",
                plain.display()
            ))
        );
        assert_eq!(reading.head, None);
        assert_eq!(reading.bring_back.refusal.as_deref(), Some(NO_COMMAND));
        assert_eq!(offer_of(&reading), ["", "", ""]);
    }

    /// The line of a read that ended before it had a commit.
    const NO_COMMAND: &str = "No command is offered: no commit was read from the sandbox, and each command names the commit it brings.";

    fn view_of(fixture: &Fixture, reading: SandboxReading) -> SandboxDiffView {
        SandboxDiffView {
            reading: Some(reading),
            ..SandboxDiffView::reading(fixture.request(), 1)
        }
    }

    fn texts(view: &SandboxDiffView) -> Vec<String> {
        view.rows().into_iter().map(|row| row.text).collect()
    }

    #[test]
    fn a_branch_without_a_commit_and_a_head_that_is_no_commit_offer_no_command() {
        let fixture = fixture();
        let unborn = fixture.dir.path().join("unborn");
        std::fs::create_dir(&unborn).expect("unborn");
        git(
            &unborn,
            &["init", "-q", &format!("--initial-branch=seed/{SESSION}")],
        );
        let mut request = fixture.request();
        request.sandbox_root = Some(unborn);
        let reading = read_sandbox_beside(&request, &ReadLimits::default(), &no_property());
        assert_eq!(reading.refusal, None);
        assert_eq!(reading.head, None);
        assert!(reading.branch_expected);
        assert_eq!(offer_of(&reading), ["", "", ""]);
        let view = view_of(&fixture, reading);
        assert!(view.commands().is_empty(), "{:?}", view.commands());
        let rows = texts(&view);
        for line in [
            "  The branch has no commit yet, so there is nothing to compare.",
            "  No command is offered: the branch has no commit yet, so there is nothing to bring back.",
        ] {
            assert!(rows.iter().any(|row| row == line), "{line:?} in {rows:#?}");
        }

        // A tree's id where the branch should name a commit.
        let tree = git(&fixture.sandbox, &["rev-parse", "HEAD^{tree}"]);
        write(
            &fixture.git_dir().join(format!("refs/heads/seed/{SESSION}")),
            &format!("{tree}\n"),
        );
        let reading = fixture.read();
        assert_eq!(
            reading.refusal,
            Some(format!(
                "The sandbox's HEAD {} is not a commit. Nothing else was read.",
                &tree[..8]
            ))
        );
        assert_eq!(offer_of(&reading), ["", "", ""]);
        let view = view_of(&fixture, reading);
        assert!(view.commands().is_empty(), "{:?}", view.commands());
        let rows = texts(&view);
        assert!(
            rows.iter().any(|row| row == &format!("  {NO_COMMAND}")),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_sandbox_in_the_old_harness_property_is_not_read() {
        let fixture = fixture();
        let old = no_property().with_root(&fixture.sandbox);
        let reading = read_sandbox_beside(&fixture.request(), &ReadLimits::default(), &old);
        let refusal = reading.refusal.expect("refused");
        assert!(
            refusal.ends_with("the seed starts no program there.")
                && refusal.contains("belongs to the old harness"),
            "{refusal}"
        );
    }

    #[test]
    fn a_project_that_moved_on_gets_the_cherry_pick_command() {
        let fixture = fixture();
        let base = git(&fixture.project, &["rev-parse", "HEAD"]);
        let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        let moved = commit(&fixture.project, "p.txt", "project\n", "project work");
        let reading = fixture.read();
        assert!(reading.project_moved_on);
        assert_eq!(
            reading.project,
            format!(
                "{} has moved on to {} since the session started at {}: a fast-forward is refused. Use the cherry-pick command, or merge by hand.",
                fixture.project.display(),
                &moved[..8],
                &base[..8]
            )
        );
        assert_eq!(reading.commits.rows.len(), 1);
        let view = view_of(&fixture, reading);
        let [inspect, bring_in, cherry_pick] = offered(&fixture, &head);
        assert_eq!(
            view.commands(),
            [
                ("inspect", inspect.as_str()),
                ("bring in", bring_in.as_str()),
                ("cherry-pick", cherry_pick.as_str())
            ]
        );
    }

    /// `HEAD`, the bytes of the index and the status of the project checkout.
    /// The status is asked first: git may rewrite an index it refreshes.
    fn checkout_state(project: &Path) -> (String, Vec<u8>, Vec<String>) {
        let status = status_by_git(project);
        (
            head_of(project),
            std::fs::read(project.join(".git/index")).expect("index"),
            status,
        )
    }

    /// The subjects of every commit of the project checkout, newest first.
    fn subjects(project: &Path) -> Vec<String> {
        git(project, &["log", "--format=%s"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn the_offered_commands_run_in_a_shell_and_bring_in_the_commit_the_view_read() {
        let fixture = fixture();
        let base = head_of(&fixture.project);
        commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        let head = commit(&fixture.sandbox, "c.txt", "four\n", "more session work");
        let reading = fixture.read();
        assert_eq!(reading.bring_back.pinned, head);
        let [inspect, bring_in, _] = offer_of(&reading);
        let rows = texts(&view_of(&fixture, reading));
        let pinned = format!(
            "  Each command brings exactly commit {}, the sandbox's HEAD when this view read it. Commits made after this read are not brought in: press r to read again first.",
            &head[..8]
        );
        let at = rows
            .iter()
            .position(|row| row == &pinned)
            .unwrap_or_else(|| panic!("{pinned:?} in {rows:#?}"));
        assert_eq!(rows[at + 1], format!("> inspect: {inspect}"));
        assert_eq!(rows[at + 2], format!("  bring in: {bring_in}"));

        let before = checkout_state(&fixture.project);
        let shown = in_a_shell(&fixture, &inspect);
        assert!(shown.ok, "{}", shown.stderr);
        for line in ["+three", "+four", "+++ b/b.txt", "+++ b/c.txt"] {
            assert!(shown.stdout.contains(line), "{line:?} in {}", shown.stdout);
        }
        assert_eq!(checkout_state(&fixture.project), before);
        assert_eq!(before.0, base);

        let brought = in_a_shell(&fixture, &bring_in);
        assert!(brought.ok, "{}", brought.stderr);
        assert_eq!(head_of(&fixture.project), head);
        assert_eq!(
            subjects(&fixture.project),
            ["more session work", "session work", "base"]
        );
        assert_eq!(status_by_git(&fixture.project), Vec::<String>::new());
    }

    #[test]
    fn a_commit_made_after_the_read_is_not_brought_in_and_the_old_command_brought_it() {
        let fixture = fixture();
        let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        let reading = fixture.read();
        assert_eq!(reading.bring_back.pinned, head);
        let [inspect, bring_in, _] = offer_of(&reading);
        let later = commit(
            &fixture.sandbox,
            "late.txt",
            "late\n",
            "made after the read",
        );

        let shown = in_a_shell(&fixture, &inspect);
        assert!(shown.ok, "{}", shown.stderr);
        assert!(shown.stdout.contains("+three"), "{}", shown.stdout);
        assert!(
            shown.stdout.lines().all(|line| line != "+late"),
            "{}",
            shown.stdout
        );

        let brought = in_a_shell(&fixture, &bring_in);
        assert!(brought.ok, "{}", brought.stderr);
        assert_eq!(head_of(&fixture.project), head);
        assert_eq!(subjects(&fixture.project), ["session work", "base"]);
        assert!(std::fs::symlink_metadata(fixture.project.join("late.txt")).is_err());

        // The control: the text lane 11 offered, on the same fixture, brings
        // the commit nobody read.
        let project = quoted(&fixture.project);
        let old = format!(
            "git -C {project} fetch {} {EXPECTED_REF} && git -C {project} merge --ff-only FETCH_HEAD",
            quoted(&fixture.sandbox)
        );
        let control = in_a_shell(&fixture, &old);
        assert!(control.ok, "{}", control.stderr);
        assert_eq!(head_of(&fixture.project), later);
        assert!(fixture.project.join("late.txt").is_file());
    }

    #[test]
    fn cherry_pick_run_in_a_shell_brings_the_sessions_commits_and_nothing_newer() {
        let fixture = fixture();
        commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        let head = commit(&fixture.sandbox, "c.txt", "four\n", "more session work");
        let moved = commit(&fixture.project, "p.txt", "project\n", "project work");
        let reading = fixture.read();
        assert!(reading.project_moved_on);
        assert_eq!(reading.bring_back.pinned, head);
        let [_, bring_in, cherry_pick] = offer_of(&reading);
        commit(
            &fixture.sandbox,
            "late.txt",
            "late\n",
            "made after the read",
        );

        let before = checkout_state(&fixture.project);
        let refused = in_a_shell(&fixture, &bring_in);
        assert!(!refused.ok, "a fast-forward of a checkout that moved on");
        assert_eq!(checkout_state(&fixture.project), before);
        assert_eq!(before.0, moved);

        let picked = in_a_shell(&fixture, &cherry_pick);
        assert!(picked.ok, "{}", picked.stderr);
        assert_eq!(
            subjects(&fixture.project),
            ["more session work", "session work", "project work", "base"]
        );
        for file in ["b.txt", "c.txt", "p.txt"] {
            assert!(fixture.project.join(file).is_file(), "{file}");
        }
        assert!(std::fs::symlink_metadata(fixture.project.join("late.txt")).is_err());
        assert_eq!(status_by_git(&fixture.project), Vec::<String>::new());
    }

    #[test]
    fn the_commands_run_the_same_from_paths_with_a_space_a_quote_and_a_dollar() {
        let fixture = fixture_below("my project/it's $HOME");
        let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        let reading = fixture.read();
        assert_eq!(reading.bring_back.refusal, None);
        let [inspect, bring_in, _] = offer_of(&reading);
        let project = shell_quote("p", &fixture.project).expect("quoted");
        assert!(project.contains("it'\\''s $HOME"), "{project}");
        assert!(
            bring_in.starts_with(&format!("git -C {project} fetch "))
                && bring_in.ends_with(&format!(" && git -C {project} merge --ff-only {head}")),
            "{bring_in}"
        );

        let before = checkout_state(&fixture.project);
        let shown = in_a_shell(&fixture, &inspect);
        assert!(shown.ok, "{}", shown.stderr);
        assert!(shown.stdout.contains("+three"), "{}", shown.stdout);
        assert_eq!(checkout_state(&fixture.project), before);

        let brought = in_a_shell(&fixture, &bring_in);
        assert!(brought.ok, "{}", brought.stderr);
        assert_eq!(head_of(&fixture.project), head);

        commit(&fixture.project, "p.txt", "project\n", "project work");
        let next = commit(&fixture.sandbox, "c.txt", "four\n", "more session work");
        let reading = fixture.read();
        assert!(reading.project_moved_on);
        assert_eq!(reading.bring_back.pinned, next);
        let picked = in_a_shell(&fixture, &reading.bring_back.cherry_pick);
        assert!(picked.ok, "{}", picked.stderr);
        assert_eq!(
            subjects(&fixture.project),
            ["more session work", "project work", "session work", "base"]
        );
    }

    #[test]
    fn a_head_the_expected_branch_does_not_hold_stops_every_command_and_changes_nothing() {
        let fixture = fixture();
        let sandbox = &fixture.sandbox;
        git(sandbox, &["checkout", "-q", "-b", "other"]);
        let head = commit(sandbox, "o.txt", "other\n", "on another branch");
        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert!(!reading.branch_expected);
        assert_eq!(
            reading.branch,
            format!(
                "other, NOT the expected branch seed/{SESSION}. The commands below fetch seed/{SESSION}, which may not hold the commit read here; a command then stops and changes nothing in the checkout."
            )
        );
        assert_eq!(reading.bring_back.pinned, head);
        assert_eq!(offer_of(&reading), offered(&fixture, &head));

        let before = checkout_state(&fixture.project);
        for command in offer_of(&reading) {
            let stopped = in_a_shell(&fixture, &command);
            assert!(!stopped.ok, "{command}\n{}", stopped.stdout);
            assert_eq!(checkout_state(&fixture.project), before, "{command}");
        }

        // The control: once the checkout holds that commit, the same text
        // brings it in, so it was the missing commit that stopped it.
        git(&fixture.project, &["fetch", "-q", "../sandbox", "other"]);
        let brought = in_a_shell(&fixture, &reading.bring_back.bring_in);
        assert!(brought.ok, "{}", brought.stderr);
        assert_eq!(head_of(&fixture.project), head);
    }

    #[test]
    fn a_detached_head_is_named_with_the_same_warning() {
        let fixture = fixture();
        let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        git(&fixture.sandbox, &["checkout", "-q", "--detach"]);
        let reading = fixture.read();
        assert_eq!(
            reading.branch,
            format!(
                "detached HEAD, not on the expected branch seed/{SESSION}. The commands below fetch seed/{SESSION}, which may not hold the commit read here; a command then stops and changes nothing in the checkout."
            )
        );
        assert_eq!(reading.bring_back.pinned, head);
    }

    #[test]
    fn a_start_that_cannot_be_told_lists_the_last_ten_commits_and_says_so() {
        let fixture = fixture();
        for n in 0..12 {
            commit(
                &fixture.sandbox,
                "a.txt",
                &format!("{n}\n"),
                &format!("change {n}"),
            );
        }
        let mut request = fixture.request();
        request.working_dir = fixture.dir.path().join("no-project");
        let reading = read_sandbox_beside(&request, &ReadLimits::default(), &no_property());
        assert_eq!(reading.commits_heading, "Last 10 commits");
        assert_eq!(reading.commits.rows.len(), 10);
        assert!(reading.commits.rows[0].ends_with(" change 11"));
        assert_eq!(
            reading.commits.note.as_deref(),
            Some(
                "The session's starting commit cannot be told (the project checkout could not be asked: it is not on disk), so these are the newest commits of the branch, not only the session's."
            )
        );
        assert_eq!(
            reading.committed_diff,
            Part::explained(
                "The diff of the session's commits is not shown: its starting commit cannot be told."
            )
        );
    }

    /// A program that leaves `markers/<name>` when it runs, then runs `then`.
    fn marker_program(fixture: &Fixture, name: &str, then: &str) -> PathBuf {
        let bin = fixture.dir.path().join("bin");
        let markers = fixture.dir.path().join("markers");
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::create_dir_all(&markers).expect("markers");
        let program = bin.join(name);
        write(
            &program,
            &format!(
                "#!/bin/sh\n: > '{}'\n{then}\n",
                markers.join(name).display()
            ),
        );
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");
        program
    }

    fn markers(fixture: &Fixture) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(fixture.dir.path().join("markers"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn clear_markers(fixture: &Fixture) {
        for name in markers(fixture) {
            let _ = std::fs::remove_file(fixture.dir.path().join("markers").join(name));
        }
    }

    /// Whether the program of `route` started in `run`, by its marker;
    /// otherwise the text of [`control_failure`].
    fn control(fixture: &Fixture, route: &str, run: &PlainGit) -> Result<(), String> {
        let started = markers(fixture);
        if started.iter().any(|name| name == route) {
            return Ok(());
        }
        Err(control_failure(route, &started, run))
    }

    /// Fails with the text of [`control_failure`] unless the program of each
    /// of `routes` started in `run`, then clears the markers for the next
    /// control.
    fn assert_started(fixture: &Fixture, routes: &[&str], run: &PlainGit) {
        for route in routes {
            if let Err(text) = control(fixture, route, run) {
                panic!("{text}");
            }
        }
        clear_markers(fixture);
    }

    fn append(path: &Path, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open");
        file.write_all(text.as_bytes()).expect("append");
    }

    /// A commit on top of `HEAD` that carries a signature header, so a log
    /// that shows signatures starts `gpg.program`.
    fn signed_commit(sandbox: &Path) -> String {
        let tree = git(sandbox, &["rev-parse", "HEAD^{tree}"]);
        let parent = git(sandbox, &["rev-parse", "HEAD"]);
        let body = format!(
            "tree {tree}\nparent {parent}\nauthor t <t@example.invalid> 1767225600 +0000\ncommitter t <t@example.invalid> 1767225600 +0000\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n fake\n -----END PGP SIGNATURE-----\n\nsigned\n"
        );
        let mut child = git_command(sandbox)
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("hash-object");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(body.as_bytes())
            .expect("commit body");
        let output = child.wait_with_output().expect("hash-object ends");
        let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        git(
            sandbox,
            &["update-ref", &format!("refs/heads/seed/{SESSION}"), &id],
        );
        id
    }

    /// Longest wait for what the terminal of [`log_on_a_terminal`] received,
    /// once its git has ended.
    const TERMINAL_OUTPUT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

    /// Runs `git log -1` with its output on a terminal, which is the only way
    /// git starts a pager. What the terminal received stands where a run
    /// without a terminal has git's stderr. The command carries neither
    /// `GIT_PAGER` nor `PAGER` from the test process: git reads `GIT_PAGER`
    /// before `core.pager`, so a shell that exports `GIT_PAGER=cat` would keep
    /// the fixture's pager from starting (#1380). The three repository
    /// variables go as in `git_command`.
    fn log_on_a_terminal(sandbox: &Path) -> PlainGit {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("a pty");
        let mut command = CommandBuilder::new("git");
        command.cwd(sandbox);
        command.args(["log", "-1"]);
        command.env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.env("TERM", "xterm");
        for inherited in [
            "GIT_PAGER",
            "PAGER",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
        ] {
            command.env_remove(inherited);
        }
        let mut child = pair.slave.spawn_command(command).expect("git on a pty");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let (received, terminal) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = reader.read_to_end(&mut sink);
            let _ = received.send(sink);
        });
        let ended = match child.wait() {
            Ok(status) => format!("{status:?}"),
            Err(error) => format!("git was not waited for: {error}"),
        };
        let stderr = match terminal.recv_timeout(TERMINAL_OUTPUT_WAIT) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => "(the terminal's output did not end in 2 s and is not shown)".to_string(),
        };
        PlainGit {
            args: vec!["log".to_string(), "-1".to_string()],
            ended,
            stderr,
        }
    }

    /// A `process` filter that leaves at once, without a word of the
    /// long-running filter protocol.
    const LEAVES_AT_ONCE: &str = "";

    /// Shell lines that read git's packets up to and including one flush
    /// packet (`0000`), or to the end of the input.
    const READ_TO_A_FLUSH: &str = "while :; do\n  len=$(dd bs=1 count=4 2>/dev/null)\n  case \"$len\" in 0000|'') break;; esac\n  dd bs=1 count=$((0x$len - 4)) >/dev/null 2>&1\ndone";

    /// A `process` filter that reads the whole of git's greeting and leaves
    /// without an answer, so git is reading when the program ends.
    fn hangs_up_after_the_greeting() -> String {
        READ_TO_A_FLUSH.to_string()
    }

    /// A `process` filter that answers with a line that is no greeting, at
    /// which git gives the filter up and goes on. It reads git's greeting, so
    /// no write of git meets a closed pipe.
    fn answers_a_wrong_greeting() -> String {
        format!("printf '0009nope\\n'\n{READ_TO_A_FLUSH}")
    }

    /// A `process` filter that greets as the protocol asks, reads git's
    /// greeting and its list of capabilities, and then names a capability git
    /// did not offer, at which git stops with a fatal error.
    fn names_an_unsupported_capability() -> String {
        format!(
            "printf '0016git-filter-server\\n000eversion=2\\n0000'\n{READ_TO_A_FLUSH}\n{READ_TO_A_FLUSH}\nprintf '0015capability=bogus\\n0000'"
        )
    }

    /// [`hostile_fixture_with`] and a `process` filter that leaves at once.
    fn hostile_fixture() -> Fixture {
        hostile_fixture_with(LEAVES_AT_ONCE)
    }

    /// One sandbox whose config and attributes name a program for every
    /// route of the brief: fsmonitor, a hooks path, a pager, an external
    /// diff, a diff driver's command and textconv, a gpg program behind
    /// `log.showSignature`, and a clean and a process filter. The process
    /// filter leaves its marker and then runs the shell lines `process`.
    fn hostile_fixture_with(process: &str) -> Fixture {
        let fixture = fixture();
        let sandbox = &fixture.sandbox;
        commit(sandbox, "a.txt", "one\ntwo\n", "text");
        commit(sandbox, "b.dat", "data\n", "data");
        commit(sandbox, "plain.md", "plain\n", "plain");
        signed_commit(sandbox);
        let hooks = fixture.dir.path().join("hooks");
        std::fs::create_dir(&hooks).expect("hooks");
        let hook = marker_program(&fixture, "hook", "");
        std::fs::copy(&hook, hooks.join("post-index-change")).expect("hook");
        let config = format!(
            "[core]\n\tfsmonitor = {}\n\thooksPath = {}\n\tpager = {}\n[diff]\n\texternal = {}\n[diff \"evil\"]\n\tcommand = {}\n\ttextconv = {}\n[gpg]\n\tprogram = {}\n[log]\n\tshowSignature = true\n[filter \"evil\"]\n\tclean = {}\n[filter \"evil2\"]\n\tprocess = {}\n",
            marker_program(&fixture, "fsmonitor", "").display(),
            hooks.display(),
            marker_program(&fixture, "pager", "cat >/dev/null").display(),
            marker_program(&fixture, "extdiff", "").display(),
            marker_program(&fixture, "drvdiff", "").display(),
            marker_program(&fixture, "textconv", "cat \"$1\"").display(),
            marker_program(&fixture, "gpg", "").display(),
            marker_program(&fixture, "clean", "cat").display(),
            marker_program(&fixture, "process", process).display(),
        );
        append(&fixture.git_dir().join("config"), &config);
        write(
            &fixture.git_dir().join("info/attributes"),
            "*.txt filter=evil diff=evil\n*.dat filter=evil2\n",
        );
        write(
            &sandbox.join(".gitattributes"),
            "*.txt filter=evil diff=evil\n*.dat filter=evil2\n",
        );
        write(&sandbox.join("a.txt"), "one\ntwo\ndirty\n");
        write(&sandbox.join("b.dat"), "data\nmore\n");
        write(&sandbox.join("plain.md"), "plain\nmore\n");
        clear_markers(&fixture);
        fixture
    }

    /// The controls of [`hostile_fixture_with`]: plain git in the sandbox
    /// starts the program of every route. A diff is limited to the path of
    /// its route, because git converts every changed path that has a filter
    /// before it writes the first patch: over the whole tree the `process`
    /// filter of `b.dat` starts before any diff program, and a git that stops
    /// at that filter starts none of them.
    fn every_control_starts_its_program(fixture: &Fixture) {
        let sandbox = &fixture.sandbox;
        clear_markers(fixture);

        let run = plain_git(sandbox, &["status", "--short"]);
        assert_started(fixture, &["fsmonitor", "hook"], &run);

        let run = plain_git(sandbox, &["--no-pager", "diff", "HEAD", "--", "a.txt"]);
        assert_started(fixture, &["clean", "drvdiff"], &run);

        let run = plain_git(sandbox, &["--no-pager", "diff", "HEAD", "--", "b.dat"]);
        assert_started(fixture, &["process"], &run);

        let run = plain_git(sandbox, &["--no-pager", "diff", "HEAD", "--", "plain.md"]);
        assert_started(fixture, &["extdiff"], &run);

        let run = plain_git(
            sandbox,
            &["--no-pager", "diff", "--no-ext-diff", "HEAD", "--", "a.txt"],
        );
        assert_started(fixture, &["textconv"], &run);

        let run = plain_git(sandbox, &["--no-pager", "log", "-1"]);
        assert_started(fixture, &["gpg"], &run);

        let run = log_on_a_terminal(sandbox);
        assert_started(fixture, &["pager"], &run);
    }

    #[test]
    fn a_hostile_sandbox_runs_none_of_its_programs_and_each_control_does() {
        let fixture = hostile_fixture();

        let reading = fixture.read();
        assert_eq!(
            markers(&fixture),
            Vec::<String>::new(),
            "the view's read started a program the sandbox names"
        );
        assert_eq!(reading.refusal, None);
        for row in [" M a.txt", " M b.dat", " M plain.md"] {
            assert!(
                reading.status.rows.iter().any(|shown| shown == row),
                "{row}"
            );
        }
        let uncommitted = all_rows(&reading.uncommitted_diff);
        assert!(uncommitted.contains("+dirty"), "{uncommitted}");
        assert!(
            reading.commits.rows[0].ends_with(" signed"),
            "{:?}",
            reading.commits.rows
        );
        assert!(all_rows(&reading.committed_diff).contains("+two"));

        // The controls: the same repository read with plain git starts each
        // program, so the assertion above is known to bite.
        every_control_starts_its_program(&fixture);
    }

    /// What the one `git diff HEAD` over every path does with a `process`
    /// filter.
    enum OneDiff {
        /// Git gives the filter up and starts both diff programs.
        GoesOn,
        /// Git stops at the filter and starts no diff program.
        Stops,
        /// One or the other, by the git: one that reads the filter's answer
        /// and stops when none comes, or one that goes on without the filter.
        GoesOnOrStops,
    }

    /// For each kind of `process` filter: the view's read starts nothing,
    /// every control starts its program, and the one `git diff HEAD` over
    /// every path, which stood for four routes before each route had a
    /// control of its own, goes on or stops as [`OneDiff`] says.
    #[test]
    fn each_control_starts_its_program_whether_git_goes_on_past_the_process_filter_or_stops_at_it()
    {
        for (what, process, expected) in [
            (
                "leaves at once",
                LEAVES_AT_ONCE.to_string(),
                OneDiff::GoesOnOrStops,
            ),
            (
                "hangs up after git's greeting",
                hangs_up_after_the_greeting(),
                OneDiff::GoesOnOrStops,
            ),
            (
                "answers a wrong greeting",
                answers_a_wrong_greeting(),
                OneDiff::GoesOn,
            ),
            (
                "names an unsupported capability",
                names_an_unsupported_capability(),
                OneDiff::Stops,
            ),
        ] {
            let fixture = hostile_fixture_with(&process);

            let reading = fixture.read();
            assert_eq!(
                markers(&fixture),
                Vec::<String>::new(),
                "a process filter that {what}: the view's read started a program"
            );
            assert_eq!(reading.refusal, None, "a process filter that {what}");

            every_control_starts_its_program(&fixture);

            let run = plain_git(&fixture.sandbox, &["--no-pager", "diff", "HEAD"]);
            let started = markers(&fixture);
            let has = |route: &str| started.iter().any(|name| name == route);
            let went_on = run.ended == "exit status: 0" && has("drvdiff") && has("extdiff");
            let stopped = run.ended != "exit status: 0" && !has("drvdiff") && !has("extdiff");
            let as_expected = match expected {
                OneDiff::GoesOn => went_on,
                OneDiff::Stops => stopped,
                OneDiff::GoesOnOrStops => went_on || stopped,
            };
            assert!(
                as_expected && has("clean") && has("process"),
                "a process filter that {what}, the one diff over every path:\n{}",
                what_git_did(&started, &run)
            );
        }
    }

    /// The plain `git status --short` starts two programs, the fsmonitor one
    /// first. Whatever that one does, git goes on to write the index and
    /// start the hook.
    #[test]
    fn a_fsmonitor_program_that_fails_does_not_keep_the_hook_from_starting() {
        for then in ["exit 1", "printf 'rubbish'", "kill -9 $$"] {
            let fixture = hostile_fixture();
            marker_program(&fixture, "fsmonitor", then);
            clear_markers(&fixture);

            let run = plain_git(&fixture.sandbox, &["status", "--short"]);
            assert_started(&fixture, &["fsmonitor", "hook"], &run);
        }
    }

    /// Three cases: a route with no program in the config (the driver of
    /// `a.txt` has no command, so its diff goes to the external diff
    /// program); a git that another route's program ended, whose exit status
    /// and last words are in the text; and the bound of the stderr shown,
    /// kept on a character boundary, with a git that never ran.
    #[test]
    fn a_control_whose_program_does_not_start_fails_with_its_route_and_what_git_did() {
        let fixture = hostile_fixture();
        git(
            &fixture.sandbox,
            &["config", "--unset", "diff.evil.command"],
        );
        git(&fixture.sandbox, &["config", "--unset", "core.fsmonitor"]);
        clear_markers(&fixture);
        let run = plain_git(
            &fixture.sandbox,
            &["--no-pager", "diff", "HEAD", "--", "a.txt"],
        );
        assert_eq!(control(&fixture, "clean", &run), Ok(()));
        assert_eq!(
            control(&fixture, "drvdiff", &run),
            Err("control `drvdiff`: its program did not start.\n\
                 programs started: clean, extdiff\n\
                 git arguments: --no-pager diff HEAD -- a.txt\n\
                 git ended with: exit status: 0\n\
                 git's stderr (0 bytes):\n"
                .to_string())
        );

        let fixture = hostile_fixture_with(&names_an_unsupported_capability());
        let run = plain_git(
            &fixture.sandbox,
            &["--no-pager", "diff", "HEAD", "--", "b.dat"],
        );
        assert_eq!(control(&fixture, "process", &run), Ok(()));
        let text = control(&fixture, "extdiff", &run).expect_err("no diff program started");
        assert!(
            text.starts_with("control `extdiff`: its program did not start.\nprograms started: "),
            "{text}"
        );
        assert!(
            text.contains(
                "\ngit arguments: --no-pager diff HEAD -- b.dat\n\
                 git ended with: exit status: 128\n\
                 git's stderr ("
            ),
            "{text}"
        );
        assert!(text.contains("unsupported capability 'bogus'"), "{text}");

        let long = PlainGit {
            args: vec!["status".to_string(), "--short".to_string()],
            ended: "signal: 9 (SIGKILL)".to_string(),
            stderr: format!("x{}", "é".repeat(1500)),
        };
        assert_eq!(
            control_failure("hook", &["fsmonitor".to_string()], &long),
            format!(
                "control `hook`: its program did not start.\n\
                 programs started: fsmonitor\n\
                 git arguments: status --short\n\
                 git ended with: signal: 9 (SIGKILL)\n\
                 git's stderr (first 1999 of 3001 bytes):\nx{}",
                "é".repeat(999)
            )
        );
        let none = PlainGit {
            args: vec!["status".to_string()],
            ended: "git did not start: no such file".to_string(),
            stderr: String::new(),
        };
        assert_eq!(
            control_failure("fsmonitor", &[], &none),
            "control `fsmonitor`: its program did not start.\n\
             programs started: nothing\n\
             git arguments: status\n\
             git ended with: git did not start: no such file\n\
             git's stderr (0 bytes):\n"
        );
    }

    #[test]
    fn a_promisor_remote_named_by_the_sandbox_is_not_fetched_from() {
        let fixture = fixture();
        let sandbox = &fixture.sandbox;
        let base = git(sandbox, &["rev-parse", "HEAD"]);
        let head = commit(sandbox, "b.txt", "three\n", "session work");
        let blob = git(sandbox, &["rev-parse", "HEAD:b.txt"]);
        std::fs::remove_file(
            fixture
                .git_dir()
                .join("objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .expect("the blob is a loose object");
        let config = format!(
            "[extensions]\n\tpartialClone = hostile\n[remote \"hostile\"]\n\turl = {}\n\tpromisor = true\n\tuploadpack = {}\n",
            fixture.project.display(),
            marker_program(&fixture, "uploadpack", "").display(),
        );
        append(&fixture.git_dir().join("config"), &config);

        let reading = fixture.read();
        assert_eq!(markers(&fixture), Vec::<String>::new());
        assert_eq!(reading.commits.rows.len(), 1);

        let run = plain_git(
            sandbox,
            &[
                "--no-pager",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                &base,
                &head,
            ],
        );
        let started = markers(&fixture);
        assert_eq!(
            started,
            ["uploadpack"],
            "{}",
            control_failure("uploadpack", &started, &run)
        );
    }

    #[test]
    fn a_nested_repository_with_its_own_config_is_not_entered() {
        let fixture = fixture();
        let sandbox = &fixture.sandbox;
        let nested = sandbox.join("nested");
        std::fs::create_dir(&nested).expect("nested");
        git(&nested, &["init", "-q", "--initial-branch=main"]);
        commit(&nested, "f.txt", "inner\n", "inner");
        git(sandbox, &["add", "--", "nested"]);
        git(sandbox, &["commit", "-q", "-m", "a nested repository"]);
        append(
            &nested.join(".git/config"),
            &format!(
                "[core]\n\tfsmonitor = {}\n",
                marker_program(&fixture, "nested-fsmonitor", "").display()
            ),
        );
        write(&nested.join("f.txt"), "inner\nmore\n");

        let reading = fixture.read();
        assert_eq!(markers(&fixture), Vec::<String>::new());
        assert_eq!(reading.refusal, None);

        let run = plain_git(sandbox, &["status", "--short"]);
        let started = markers(&fixture);
        assert_eq!(
            started,
            ["nested-fsmonitor"],
            "{}",
            control_failure("nested-fsmonitor", &started, &run)
        );
    }

    /// Hooks git may start in a repository; each is a marker program here.
    const HOOKS: [&str; 16] = [
        "pre-receive",
        "update",
        "post-receive",
        "post-update",
        "reference-transaction",
        "pre-auto-gc",
        "post-checkout",
        "post-merge",
        "post-index-change",
        "pre-commit",
        "post-commit",
        "pre-push",
        "push-to-checkout",
        "proc-receive",
        "post-rewrite",
        "pre-rebase",
    ];

    fn hooks_in(fixture: &Fixture, dir: &Path) {
        std::fs::create_dir_all(dir).expect("hooks dir");
        for name in HOOKS {
            let program = marker_program(fixture, &format!("hook-{name}"), "");
            std::fs::copy(&program, dir.join(name)).expect("hook");
        }
    }

    /// Gives the sandbox's config every key a fetch from it might read, each
    /// naming a marker program: a pack hook, a command for the refs of an
    /// alternate (and an alternate), ssh, proxy, askpass, editor and
    /// credential programs, and aliases for the two commands a fetch starts
    /// in the sandbox. Puts sixteen hooks into `.git/hooks` and into the
    /// directory lane 11's hostile sandbox names as its hooks path.
    fn name_programs_for_a_fetch(fixture: &Fixture) {
        hooks_in(fixture, &fixture.dir.path().join("hooks"));
        hooks_in(fixture, &fixture.git_dir().join("hooks"));
        let config = format!(
            "[uploadpack]\n\tpackObjectsHook = {}\n[core]\n\talternateRefsCommand = {}\n\tsshCommand = {}\n\tgitProxy = {}\n\taskPass = {}\n\teditor = {}\n[credential]\n\thelper = {}\n[alias]\n\tupload-pack = !{}\n\tpack-objects = !{}\n",
            marker_program(fixture, "packhook-sandbox", "exec \"$@\"").display(),
            marker_program(fixture, "altrefs", "").display(),
            marker_program(fixture, "ssh", "").display(),
            marker_program(fixture, "proxy", "").display(),
            marker_program(fixture, "askpass", "").display(),
            marker_program(fixture, "editor", "").display(),
            marker_program(fixture, "credential", "").display(),
            marker_program(fixture, "alias-upload-pack", "").display(),
            marker_program(fixture, "alias-pack-objects", "").display(),
        );
        append(&fixture.git_dir().join("config"), &config);
        write(
            &fixture.git_dir().join("objects/info/alternates"),
            &format!("{}\n", fixture.project.join(".git/objects").display()),
        );
        clear_markers(fixture);
    }

    /// Lane 11's hostile sandbox with its attributes committed, then
    /// [`name_programs_for_a_fetch`]. Its hooks path is in force.
    fn hostile_fetch_fixture() -> Fixture {
        let fixture = hostile_fixture();
        git(&fixture.sandbox, &["add", "--", ".gitattributes"]);
        git(&fixture.sandbox, &["commit", "-q", "-m", "attributes"]);
        name_programs_for_a_fetch(&fixture);
        fixture
    }

    /// A fresh clone of the fixture's project: it lacks the session's
    /// commits, so a fetch into it makes the sandbox build a pack.
    fn another_project(fixture: &Fixture, name: &str) -> PathBuf {
        git(
            fixture.dir.path(),
            &["clone", "-q", "--no-hardlinks", "project", name],
        );
        fixture.dir.path().join(name)
    }

    /// The fetch lane 11 offered, with nothing added.
    fn plain_fetch(fixture: &Fixture, project: &Path) -> String {
        format!(
            "git -C {} fetch {} {EXPECTED_REF}",
            quoted(project),
            quoted(&fixture.sandbox)
        )
    }

    fn git_version() -> String {
        git(Path::new("/"), &["--version"])
    }

    #[test]
    fn a_plain_fetch_from_a_hostile_sandbox_starts_none_of_its_programs_with_this_git() {
        let fixture = hostile_fetch_fixture();
        let none = Vec::<String>::new();

        // The control comes first: the fetch with nothing added.
        let plain = another_project(&fixture, "plain");
        let fetched = in_a_shell(&fixture, &plain_fetch(&fixture, &plain));
        assert!(fetched.ok, "{}", fetched.stderr);
        assert_eq!(markers(&fixture), none, "{}", git_version());

        // The sandbox's pack hook was passed over, not missed: the same kind
        // of hook runs when the operator's side names it for the program the
        // fetch starts in the sandbox.
        let hook = marker_program(&fixture, "packhook-operator", "exec \"$@\"");
        let named = another_project(&fixture, "named");
        let fetched = in_a_shell(
            &fixture,
            &format!(
                "git -C {} fetch --upload-pack='git -c uploadpack.packObjectsHook={} upload-pack' {} {EXPECTED_REF}",
                quoted(&named),
                hook.display(),
                quoted(&fixture.sandbox)
            ),
        );
        assert!(fetched.ok, "{}", fetched.stderr);
        assert_eq!(markers(&fixture), ["packhook-operator"]);
        clear_markers(&fixture);

        // Config given to the operator's own git does not reach that
        // program, by an option or by the environment.
        let by_option = another_project(&fixture, "by-option");
        let fetched = in_a_shell(
            &fixture,
            &format!(
                "git -C {} -c uploadpack.packObjectsHook={} fetch {} {EXPECTED_REF}",
                quoted(&by_option),
                hook.display(),
                quoted(&fixture.sandbox)
            ),
        );
        assert!(fetched.ok, "{}", fetched.stderr);
        assert_eq!(markers(&fixture), none);
        let by_env = another_project(&fixture, "by-env");
        let fetched = in_a_shell_with(
            &fixture,
            &plain_fetch(&fixture, &by_env),
            &[
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "uploadpack.packObjectsHook"),
                ("GIT_CONFIG_VALUE_0", &hook.display().to_string()),
            ],
        );
        assert!(fetched.ok, "{}", fetched.stderr);
        assert_eq!(markers(&fixture), none);
    }

    #[test]
    fn the_offered_commands_start_no_program_a_hostile_sandbox_names() {
        let hostile = hostile_fetch_fixture();
        let none = Vec::<String>::new();
        let head = head_of(&hostile.sandbox);
        let reading = hostile.read();
        assert_eq!(markers(&hostile), none);
        assert_eq!(reading.bring_back.pinned, head);
        assert_eq!(offer_of(&reading), offered(&hostile, &head));
        let [inspect, bring_in, _] = offer_of(&reading);

        let shown = in_a_shell(&hostile, &inspect);
        assert!(shown.ok, "{}", shown.stderr);
        for line in ["+*.txt filter=evil diff=evil", "+two", "+data"] {
            assert!(shown.stdout.contains(line), "{line:?} in {}", shown.stdout);
        }
        assert_eq!(markers(&hostile), none);

        let brought = in_a_shell(&hostile, &bring_in);
        assert!(brought.ok, "{}", brought.stderr);
        assert_eq!(head_of(&hostile.project), head);
        assert_eq!(
            std::fs::read_to_string(hostile.project.join(".gitattributes")).expect("attributes"),
            "*.txt filter=evil diff=evil\n*.dat filter=evil2\n"
        );
        assert_eq!(markers(&hostile), none);

        // The cherry-pick command, for a checkout that moved on. This
        // sandbox names no hooks path, so its `.git/hooks` is in force.
        let fixture = fixture();
        let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        commit(&fixture.project, "p.txt", "project\n", "project work");
        name_programs_for_a_fetch(&fixture);
        let reading = fixture.read();
        assert_eq!(markers(&fixture), none);
        assert!(reading.project_moved_on);
        assert_eq!(offer_of(&reading), offered(&fixture, &head));
        let picked = in_a_shell(&fixture, &reading.bring_back.cherry_pick);
        assert!(picked.ok, "{}", picked.stderr);
        assert_eq!(
            subjects(&fixture.project),
            ["session work", "project work", "base"]
        );
        assert_eq!(markers(&fixture), none);
    }

    /// Lane 11's promisor sandbox: one object of the session's commit is
    /// missing, and the config names a promisor remote whose `uploadpack` is
    /// a marker program.
    fn promisor_fixture() -> (Fixture, String) {
        let fixture = fixture();
        let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        let blob = git(&fixture.sandbox, &["rev-parse", "HEAD:b.txt"]);
        std::fs::remove_file(
            fixture
                .git_dir()
                .join("objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .expect("the blob is a loose object");
        let config = format!(
            "[extensions]\n\tpartialClone = hostile\n[remote \"hostile\"]\n\turl = {}\n\tpromisor = true\n\tuploadpack = {}\n",
            fixture.project.display(),
            marker_program(&fixture, "uploadpack", "").display(),
        );
        append(&fixture.git_dir().join("config"), &config);
        (fixture, head)
    }

    #[test]
    fn only_a_plain_fetch_that_allows_lazy_fetching_runs_a_promisor_remotes_program() {
        let (fixture, head) = promisor_fixture();
        let none = Vec::<String>::new();
        let allowed = [("GIT_NO_LAZY_FETCH", "0")];
        let before = checkout_state(&fixture.project);

        // The control comes first. With nothing in the environment this git
        // refuses the lazy fetch by itself; with the variable that allows
        // it, the plain fetch starts the sandbox's program.
        let plain = plain_fetch(&fixture, &fixture.project);
        let refused = in_a_shell(&fixture, &plain);
        assert!(!refused.ok, "the sandbox lacks an object of its commit");
        assert_eq!(markers(&fixture), none, "{}", git_version());
        let fired = in_a_shell_with(&fixture, &plain, &allowed);
        assert!(!fired.ok, "the marker program serves no object");
        assert_eq!(markers(&fixture), ["uploadpack"], "{}", git_version());
        clear_markers(&fixture);

        let reading = fixture.read();
        assert_eq!(reading.bring_back.pinned, head);
        for command in offer_of(&reading) {
            let stopped = in_a_shell_with(&fixture, &command, &allowed);
            assert!(!stopped.ok, "{command}\n{}", stopped.stdout);
            assert_eq!(markers(&fixture), none, "{command}");
            assert_eq!(checkout_state(&fixture.project), before, "{command}");
        }

        // The other closing: the variable set in the line itself wins over
        // the environment. It is not what the view offers, because a git
        // that does not know the variable would ignore it.
        let stopped = in_a_shell_with(&fixture, &format!("GIT_NO_LAZY_FETCH=1 {plain}"), &allowed);
        assert!(!stopped.ok);
        assert_eq!(markers(&fixture), none);
    }

    #[test]
    fn a_branch_named_like_an_option_or_a_command_never_reaches_the_commands() {
        for name in ["--upload-pack=x", "$(touch y)"] {
            let fixture = fixture();
            let head = git(&fixture.sandbox, &["rev-parse", "HEAD"]);
            write(
                &fixture.git_dir().join("refs/heads").join(name),
                &format!("{head}\n"),
            );
            write(
                &fixture.git_dir().join("HEAD"),
                &format!("ref: refs/heads/{name}\n"),
            );
            let reading = fixture.read();
            assert_eq!(reading.refusal, None);
            assert!(!reading.branch_expected);
            assert_eq!(
                reading.branch,
                format!(
                    "{name}, NOT the expected branch seed/{SESSION}. The commands below fetch seed/{SESSION}, which may not hold the commit read here; a command then stops and changes nothing in the checkout."
                )
            );
            assert_eq!(reading.bring_back.pinned, head);
            assert_eq!(offer_of(&reading), offered(&fixture, &head));
            for command in offer_of(&reading) {
                assert!(!command.contains(name), "{command}");
                assert!(command.contains(EXPECTED_REF), "{command}");
            }
            assert!(!fixture.project.join("y").exists() && !fixture.sandbox.join("y").exists());
        }
    }

    #[test]
    fn a_fifo_or_a_link_where_head_should_be_is_refused_without_waiting() {
        let fixture = fixture();
        let head = fixture.git_dir().join("HEAD");
        std::fs::remove_file(&head).expect("remove HEAD");
        let made = Command::new("mkfifo").arg(&head).status().expect("mkfifo");
        assert!(made.success());
        let started = Instant::now();
        let reading = fixture.read();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            reading.refusal,
            Some(format!(
                "The sandbox's HEAD could not be read: {} is not a regular file. Nothing else was read.",
                head.display()
            ))
        );

        std::fs::remove_file(&head).expect("remove the fifo");
        std::os::unix::fs::symlink(fixture.project.join(".git/HEAD"), &head).expect("symlink");
        let reading = fixture.read();
        assert_eq!(
            reading.refusal,
            Some(format!(
                "The sandbox's HEAD could not be read: {} is not a regular file. Nothing else was read.",
                head.display()
            ))
        );
    }

    #[test]
    fn a_git_that_never_answers_is_stopped_within_the_bound() {
        let fixture = fixture();
        let pid_file = fixture.dir.path().join("stub.pid");
        let stub = fixture.dir.path().join("stub-git");
        write(
            &stub,
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 600\n",
                pid_file.display()
            ),
        );
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let limits = ReadLimits {
            program: stub,
            call_timeout: Duration::from_millis(400),
            total_timeout: Duration::from_secs(2),
            ..ReadLimits::default()
        };
        let head = git(&fixture.sandbox, &["rev-parse", "HEAD"]);
        let started = Instant::now();
        let reading = read_sandbox_beside(&fixture.request(), &limits, &no_property());
        let took = started.elapsed();
        assert!(took < Duration::from_secs(3), "{took:?}");
        assert_eq!(
            reading.refusal,
            Some(format!(
                "The sandbox's HEAD {} could not be read as a commit: git did not answer within 0.4 s and was stopped. Nothing else was read.",
                &head[..8]
            ))
        );
        let pid = std::fs::read_to_string(&pid_file).expect("the stub started");
        let alive = Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .expect("kill -0");
        assert!(!alive.success(), "the stub git {pid} is still running");
    }

    /// `HEAD` and the status of a repository, as an operator's git reads them.
    fn seen_by_git(repository: &Path) -> (String, String) {
        (
            git(repository, &["rev-parse", "HEAD"]),
            git(
                repository,
                &["status", "--porcelain", "--untracked-files=all"],
            ),
        )
    }

    /// The bytes of `HEAD` and of the index file.
    fn bytes_of(repository: &Path) -> (Vec<u8>, Vec<u8>) {
        (
            std::fs::read(repository.join(".git/HEAD")).expect("HEAD"),
            std::fs::read(repository.join(".git/index")).expect("index"),
        )
    }

    #[test]
    fn reading_changes_nothing_in_the_sandbox_or_the_project() {
        let fixture = fixture();
        commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        write(&fixture.sandbox.join("a.txt"), "one\ndirty\n");
        write(&fixture.sandbox.join("untracked.txt"), "new\n");
        commit(&fixture.project, "p.txt", "project\n", "project work");
        let seen_before = (seen_by_git(&fixture.sandbox), seen_by_git(&fixture.project));
        let bytes_before = (bytes_of(&fixture.sandbox), bytes_of(&fixture.project));
        let files_before = (
            files_under(&fixture.git_dir()),
            files_under(&fixture.project.join(".git")),
        );

        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(reading.status.rows, [" M a.txt", "?? untracked.txt"]);

        // Compared before any other git runs: git itself may rewrite an index.
        assert_eq!(
            (
                files_under(&fixture.git_dir()),
                files_under(&fixture.project.join(".git")),
            ),
            files_before
        );
        assert!((bytes_of(&fixture.sandbox), bytes_of(&fixture.project)) == bytes_before);
        assert_eq!(
            (seen_by_git(&fixture.sandbox), seen_by_git(&fixture.project),),
            seen_before
        );
    }

    #[test]
    fn the_scratch_repository_is_removed_when_the_read_ends() {
        let scratch = Scratch::make(&"a".repeat(40), &no_property()).expect("scratch");
        let dir = scratch.dir.clone();
        assert!(dir.join("config").is_file() && dir.join("HEAD").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.join("info/exclude")).expect("exclude"),
            "/.rsi-build-env.json\n/.rsi-tmp/\n"
        );
        assert!(dir.starts_with(std::env::temp_dir()));
        drop(scratch);
        assert!(!dir.exists());
    }

    /// Every file below `dir` with its length, so a file git made or grew is
    /// seen.
    fn files_under(dir: &Path) -> Vec<(PathBuf, u64)> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(next) = pending.pop() {
            for entry in std::fs::read_dir(&next).expect("read dir").flatten() {
                let path = entry.path();
                let meta = entry.metadata().expect("metadata");
                if meta.is_dir() {
                    pending.push(path);
                    continue;
                }
                found.push((path, meta.len()));
            }
        }
        found.sort();
        found
    }

    #[test]
    fn a_link_where_a_directory_of_the_branch_should_be_is_refused() {
        let fixture = fixture();
        let head = commit(&fixture.sandbox, "b.txt", "three\n", "session work");
        let seed = fixture.git_dir().join("refs/heads/seed");
        let elsewhere = fixture.dir.path().join("elsewhere");
        std::fs::rename(&seed, &elsewhere).expect("move the directory away");
        assert_eq!(
            std::fs::read_to_string(elsewhere.join(SESSION))
                .expect("the loose ref")
                .trim(),
            head
        );
        std::os::unix::fs::symlink(&elsewhere, &seed).expect("link");
        let reading = fixture.read();
        assert_eq!(
            reading.refusal,
            Some(format!(
                "The sandbox's HEAD could not be read: {} is not a directory of its own (a link or another file stands there), so the branch below it is not read. Nothing else was read.",
                seed.display()
            ))
        );
        assert_eq!(reading.head, None);
        assert_eq!(reading.bring_back.refusal.as_deref(), Some(NO_COMMAND));

        // The control: the same directory with the same file, in its place
        // and not behind a link, resolves.
        std::fs::remove_file(&seed).expect("remove the link");
        std::fs::rename(&elsewhere, &seed).expect("move the directory back");
        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(reading.head.as_deref(), Some(head.as_str()));
    }

    /// A sandbox shaped as the seed's allocator makes one
    /// (crates/rsid-store/src/sandbox/git_worktree/private_layout/snapshot.rs,
    /// `allocate`): its own git directory on `seed/<session>`, the project's
    /// history borrowed from a store through `objects/info/alternates`, the
    /// branch only in `packed-refs`, and the seed's own scratch at its root
    /// (`.rsi-tmp/scratchfile`, `.rsi-build-env.json`, an empty `target`)
    /// with the allocator's two exclude lines. The project holds `a.txt`,
    /// `skipped/s.txt` and `skipped/t.txt`. With `sparse` the sandbox's
    /// config has `core.sparseCheckout = true` and its pattern leaves
    /// `skipped/` out, as `populate` does for a scope that leaves paths out.
    fn allocated_fixture(sparse: bool) -> Fixture {
        let dir = tempfile::Builder::new()
            .prefix("seed-diff-test-")
            .tempdir()
            .expect("tempdir");
        let project = dir.path().join("project");
        let sandbox = dir.path().join("sandbox");
        std::fs::create_dir_all(project.join("skipped")).expect("project");
        git(&project, &["init", "-q", "--initial-branch=main"]);
        write(&project.join("a.txt"), "one\n");
        write(&project.join("skipped/s.txt"), "absent\n");
        write(&project.join("skipped/t.txt"), "present\n");
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "-m", "base"]);
        let base = head_of(&project);
        git(
            dir.path(),
            &["clone", "-q", "--bare", "project", "store.git"],
        );
        git(
            dir.path(),
            &[
                "init",
                "-q",
                &format!("--initial-branch=seed/{SESSION}"),
                "sandbox",
            ],
        );
        write(
            &sandbox.join(".git/objects/info/alternates"),
            &format!("{}\n", dir.path().join("store.git/objects").display()),
        );
        git(
            &sandbox,
            &["update-ref", &format!("refs/heads/seed/{SESSION}"), &base],
        );
        std::fs::create_dir_all(sandbox.join(".git/info")).expect("info");
        if sparse {
            write(
                &sandbox.join(".git/info/sparse-checkout"),
                "/*\n!/skipped/\n",
            );
            git(
                &sandbox,
                &["config", "--local", "core.sparseCheckout", "true"],
            );
        }
        git(&sandbox, &["read-tree", "--reset", "-u", "HEAD"]);
        git(&sandbox, &["pack-refs", "--all"]);
        let exclude = sandbox.join(".git/info/exclude");
        let mut lines = std::fs::read_to_string(&exclude).unwrap_or_default();
        lines.push_str("/.rsi-build-env.json\n/.rsi-tmp/\n");
        write(&exclude, &lines);
        std::fs::create_dir_all(sandbox.join(".rsi-tmp")).expect("temp");
        std::fs::create_dir_all(sandbox.join("target")).expect("target");
        write(&sandbox.join(".rsi-tmp/scratchfile"), "scratch\n");
        write(&sandbox.join(".rsi-build-env.json"), "{}\n");
        Fixture {
            dir,
            project,
            sandbox,
        }
    }

    /// The files below the sandbox's object directory, as paths from it.
    fn own_objects(fixture: &Fixture) -> Vec<String> {
        let objects = fixture.git_dir().join("objects");
        files_under(&objects)
            .iter()
            .map(|(path, _)| {
                path.strip_prefix(&objects)
                    .expect("below objects")
                    .display()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn a_sandbox_shaped_as_the_allocator_makes_one_shows_every_part_and_is_brought_in() {
        let fixture = allocated_fixture(false);
        let sandbox = &fixture.sandbox;
        let base = head_of(&fixture.project);
        let loose = fixture.git_dir().join(format!("refs/heads/seed/{SESSION}"));
        assert!(std::fs::symlink_metadata(&loose).is_err(), "a loose ref");
        assert_eq!(own_objects(&fixture), ["info/alternates"]);

        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(reading.head.as_deref(), Some(base.as_str()));
        assert_eq!(
            reading.branch,
            format!("seed/{SESSION} (the expected branch of this session)")
        );
        assert_eq!(
            reading.status,
            Part::explained("Nothing is uncommitted: the working tree matches the last commit.")
        );
        assert_eq!(
            reading.commits_heading,
            format!(
                "Commits ahead of the start {} (the newest commit shared with the project checkout): none",
                &base[..8]
            )
        );

        let head = commit(sandbox, "b.txt", "three\n", "session work");
        git(sandbox, &["pack-refs", "--all"]);
        assert!(std::fs::symlink_metadata(&loose).is_err(), "a loose ref");
        assert_eq!(
            own_objects(&fixture).len(),
            4,
            "the session's commit, tree and blob, and the alternates file: {:?}",
            own_objects(&fixture)
        );
        write(&sandbox.join("a.txt"), "one\ndirty\n");
        write(&sandbox.join("other.txt"), "other\n");

        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(reading.head.as_deref(), Some(head.as_str()));
        assert!(reading.branch_expected);
        assert_eq!(reading.status.rows, [" M a.txt", "?? other.txt"]);
        assert_eq!(reading.status.note, None);
        assert_eq!(
            reading.commits_heading,
            format!(
                "Commits ahead of the start {} (the newest commit shared with the project checkout)",
                &base[..8]
            )
        );
        assert_eq!(
            reading.commits.rows,
            [format!("{} session work", &head[..8])]
        );
        assert_eq!(
            reading.committed_diff.rows[..1],
            ["diff --git a/b.txt b/b.txt"]
        );
        assert_eq!(
            reading.committed_diff.rows[3..],
            ["--- /dev/null", "+++ b/b.txt", "@@ -0,0 +1 @@", "+three"]
        );
        assert_eq!(
            reading.uncommitted_diff.rows[..1],
            ["diff --git a/a.txt b/a.txt"]
        );
        assert_eq!(
            reading.uncommitted_diff.rows[2..],
            [
                "--- a/a.txt",
                "+++ b/a.txt",
                "@@ -1 +1,2 @@",
                " one",
                "+dirty"
            ]
        );
        assert_eq!(
            reading.project,
            format!(
                "{} is at {}, the commit the session started from: the bring-in command fast-forwards it.",
                fixture.project.display(),
                &base[..8]
            )
        );
        assert_eq!(offer_of(&reading), offered(&fixture, &head));
        // Plain git, under the allocator's own exclude lines, lists the same.
        assert_eq!(status_by_git(sandbox), [" M a.txt", "?? other.txt"]);

        // Nothing excludes `target`: empty it is not listed, and every file
        // written below it is.
        write(&sandbox.join("target/built"), "built\n");
        assert_eq!(
            fixture.read().status.rows,
            [" M a.txt", "?? other.txt", "?? target/built"]
        );

        let brought = in_a_shell(&fixture, &reading.bring_back.bring_in);
        assert!(brought.ok, "{}", brought.stderr);
        assert_eq!(head_of(&fixture.project), head);
        assert_eq!(subjects(&fixture.project), ["session work", "base"]);
    }

    /// `status --short` as the view asks for it, in a scratch repository
    /// over the sandbox, with `options` before the subcommand.
    fn scratch_status(fixture: &Fixture, options: &[&str]) -> Vec<String> {
        let property = no_property();
        let limits = ReadLimits::default();
        let head = head_of(&fixture.sandbox);
        let scratch = Scratch::make(&head, &property).expect("scratch");
        scratch
            .copy_index(&fixture.git_dir(), limits.max_index_bytes)
            .expect("index");
        let reader = Reader {
            limits: &limits,
            scratch: &scratch,
            objects: fixture.git_dir().join("objects"),
            root: fixture.sandbox.clone(),
            deadline: Instant::now() + limits.total_timeout,
            property: &property,
        };
        let output = reader
            .scratch_command(&reader.root, None)
            .args(options)
            .args([
                "status",
                "--short",
                "--ignore-submodules=all",
                "--untracked-files=all",
                "--no-column",
                "--no-renames",
            ])
            .output()
            .expect("git starts");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn in_a_sparse_sandbox_an_absent_path_is_not_deleted_and_a_changed_one_is_listed() {
        let fixture = allocated_fixture(true);
        let sandbox = &fixture.sandbox;
        let index = fixture.git_dir().join("index");
        assert!(std::fs::symlink_metadata(sandbox.join("skipped")).is_err());
        assert_eq!(
            git(sandbox, &["ls-files", "-t"]),
            "H a.txt\nS skipped/s.txt\nS skipped/t.txt"
        );

        // Both paths outside the pattern are absent: nothing is deleted.
        let reading = fixture.read();
        assert_eq!(reading.refusal, None);
        assert_eq!(
            reading.status,
            Part::explained("Nothing is uncommitted: the working tree matches the last commit.")
        );
        assert_eq!(reading.uncommitted_diff, Part::explained("No difference."));

        // One of them is written to disk with other content. No plain git
        // runs in the sandbox before the view reads it: plain git would
        // clear the mark in the sandbox's index.
        std::fs::create_dir(sandbox.join("skipped")).expect("skipped");
        write(&sandbox.join("skipped/t.txt"), "present\nchanged\n");
        let before = std::fs::read(&index).expect("index");
        let reading = fixture.read();
        assert_eq!(reading.status.rows, [" M skipped/t.txt"]);
        assert_eq!(
            reading.uncommitted_diff.rows[2..],
            [
                "--- a/skipped/t.txt",
                "+++ b/skipped/t.txt",
                "@@ -1 +1,2 @@",
                " present",
                "+changed"
            ]
        );
        assert!(std::fs::read(&index).expect("index") == before);

        // The control: with the scratch's setting turned off, the same
        // status does not list the changed file; with it, it does.
        assert_eq!(
            scratch_status(&fixture, &["-c", "core.sparseCheckout=false"]),
            Vec::<String>::new()
        );
        assert_eq!(scratch_status(&fixture, &[]), [" M skipped/t.txt"]);
        // Plain git in the sandbox, under the sandbox's own config, lists it too.
        assert_eq!(status_by_git(sandbox), [" M skipped/t.txt"]);

        // The control of the first reading: without its mark the absent
        // path is listed as deleted.
        git(
            sandbox,
            &["update-index", "--no-skip-worktree", "skipped/s.txt"],
        );
        let reading = fixture.read();
        assert_eq!(
            reading.status.rows,
            [" D skipped/s.txt", " M skipped/t.txt"]
        );
    }
}
