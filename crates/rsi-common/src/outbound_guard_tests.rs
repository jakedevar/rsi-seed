//! #6864: synthetic names only.

use super::*;

const PROJECT: &str = "zephyrquill";

/// A synthetic home directory; no test depends on the real one.
const HOME: &str = "/home/quillwright";

/// A policy with no operator list (a missing list adds no terms) at [`HOME`].
fn empty() -> OutboundPolicy {
    let dir = tempfile::tempdir().unwrap();
    OutboundPolicy::load(&dir.path().join(OPERATOR_LIST_FILE))
        .unwrap()
        .with_home(Some(HOME))
}

fn policy() -> OutboundPolicy {
    let mut policy = empty();
    policy.add_project(
        PROJECT,
        Some("/srv/fixtures/quillbase-core"),
        &["git@github.com:quill-org/quillbase-core.git".to_string()],
    );
    policy.add_terms(["Marrowfen".to_string()]);
    policy
}

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_string()).collect()
}

#[test]
fn registered_project_names_paths_and_remotes_are_refused() {
    let policy = policy();
    for text in [
        "the zephyrquill lane stalled",
        "ZephyrQuill lane stalled",
        "built quillbase-core twice",
        "remote quill-org/quillbase-core",
    ] {
        assert_eq!(
            policy.check_text(text),
            Err(OutboundFinding::ProtectedTerm),
            "{text}"
        );
    }
    assert_eq!(
        policy.check_text("log at /srv/fixtures/quillbase-core/target"),
        Err(OutboundFinding::ProjectPath)
    );
    assert_eq!(policy.check_text("zephyrquillish is a word"), Ok(()));
}

#[test]
fn operator_local_terms_are_refused_case_insensitively() {
    let policy = policy();
    assert_eq!(
        policy.check_text("seen while working for marrowfen"),
        Err(OutboundFinding::ProtectedTerm)
    );
    assert_eq!(policy.check_text("merge queue stalled"), Ok(()));
}

#[test]
fn cross_project_issue_references_are_refused() {
    for text in [
        "(Quillbase #42 regressed)",
        "see Quillbase#42",
        "fixed in quill-svc #7",
        "tracked as quill-org/other#9",
        "https://github.com/quill-org/other/issues/12",
        "https://github.com/quill-org/other/pull/3",
    ] {
        assert!(has_cross_project_reference(text), "{text}");
    }
    for text in [
        "Mirrors RSI #2219 overflow",
        "Imported into the RSI tracker as Issue #12.",
        "Fixes #4 and #5; see #6",
        "regressed #9 after landing",
        "## Steps",
        "a heading anchor page#section",
    ] {
        assert!(!has_cross_project_reference(text), "{text}");
    }
    // The report repository itself may be referenced.
    let repo = default_repo();
    for text in [
        format!("https://github.com/{repo}/issues/3"),
        format!("{repo}#3"),
    ] {
        assert!(!has_cross_project_reference(&text), "{text}");
    }
}

/// A project named like RSI skips only that name: its path and its other
/// remote parts stay protected (#6873).
#[test]
fn a_project_named_like_rsi_skips_only_the_name_term() {
    let mut policy = empty();
    policy.add_project(
        "Rsi",
        Some("/srv/fixtures/rsi-fork"),
        &["git@github.com:quill-org/rsi.git".to_string()],
    );
    assert_eq!(policy.check_text("rsi report-issue failed"), Ok(()));
    assert_eq!(
        policy.check_text("log at /srv/fixtures/rsi-fork/target"),
        Err(OutboundFinding::ProjectPath)
    );
    assert_eq!(
        policy.check_text("pushed by quill-org"),
        Err(OutboundFinding::ProtectedTerm)
    );
}

#[test]
fn gh_writes_are_checked_on_arguments_and_stdin_and_reads_pass() {
    let policy = policy();
    let refused = policy
        .check_gh(
            &args(&[
                "issue",
                "create",
                "--repo",
                "o/r",
                "--title",
                "zephyrquill stall",
            ]),
            None,
        )
        .unwrap_err();
    assert_eq!(refused.field, "gh argument");
    assert_eq!(refused.finding, OutboundFinding::ProtectedTerm);
    let message = refused.to_string();
    assert!(message.starts_with("outbound_text_refused:"), "{message}");
    assert!(message.contains(OPERATOR_LIST_FILE), "{message}");

    let comment = args(&[
        "issue",
        "comment",
        "12",
        "--repo",
        "o/r",
        "--body-file",
        "-",
    ]);
    assert_eq!(
        policy
            .check_gh(&comment, Some("(Quillbase #3) again"))
            .unwrap_err()
            .finding,
        OutboundFinding::CrossProjectReference
    );
    assert_eq!(
        policy.check_gh(&comment, Some("Imported into the RSI tracker as Issue #7.")),
        Ok(())
    );
    // The repository operand is the destination, not published text.
    assert_eq!(
        policy.check_gh(
            &args(&["issue", "comment", "1", "--repo", "zephyrquill/x"]),
            Some("ok")
        ),
        Ok(())
    );
    // Reads publish nothing.
    assert_eq!(
        policy.check_gh(
            &args(&["issue", "list", "--repo", "o/r", "--search", "zephyrquill"]),
            None
        ),
        Ok(())
    );
    // Unknown commands are writes.
    assert!(
        policy
            .check_gh(&args(&["api", "-f", "body=zephyrquill"]), None)
            .is_err()
    );
}

#[test]
fn operator_list_is_read_line_by_line_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join(OPERATOR_LIST_FILE);
    assert_eq!(read_operator_terms(&missing), Ok(Vec::new()));
    std::fs::write(&missing, "# operator terms\n\n  Marrowfen  \nfenwick-ops\n").unwrap();
    assert_eq!(
        read_operator_terms(&missing),
        Ok(vec!["Marrowfen".to_string(), "fenwick-ops".to_string()])
    );
    // A directory where the file should be cannot be read: refuse.
    let unreadable = dir.path().join("as-dir");
    std::fs::create_dir(&unreadable).unwrap();
    let error = read_operator_terms(&unreadable).unwrap_err();
    assert!(error.contains("nothing was sent"), "{error}");
}

/// No RSI path reaches GitHub without the check: the system runner refuses a
/// write before it starts `gh`, so the refusal comes back even where `gh` is
/// missing.
#[test]
fn system_gh_refuses_a_write_before_starting_gh() {
    use crate::external_report::{GhError, GhRunner, SystemGh};
    let gh = SystemGh::new(policy());
    let refused = gh
        .run(
            &args(&["issue", "comment", "1", "--repo", "o/r", "--body-file", "-"]),
            Some("seen in zephyrquill"),
        )
        .unwrap_err();
    assert_eq!(
        refused,
        GhError::OutboundRefused(OutboundRefusal {
            field: "gh body",
            finding: OutboundFinding::ProtectedTerm,
        })
    );
}

/// #6907 (PM ruling): a project rooted at the home directory (or a bare home
/// root) adds no name term, so the word in prose, `$HOME` and "home directory"
/// pass, while a project folder under that home still refuses by name and path.
#[test]
fn a_project_at_a_home_directory_adds_no_name_term() {
    for root in [HOME, "/home", "/Users/", r"C:\Users"] {
        let mut policy = empty();
        policy.add_project("zephyrquill", Some(root), &[]);
        policy.add_project(
            "folderquill",
            Some(&format!("{HOME}/folderquill")),
            &["git@github.com:quill-org/quillbase-core.git".to_string()],
        );
        for text in [
            "zephyrquill lane",
            "my home lane stalled",
            "$HOME is unset in the home directory",
            &format!("log at {HOME}/src/build.log"),
        ] {
            assert_eq!(policy.check_text(text), Ok(()), "{root}: {text}");
        }
        assert_eq!(
            policy.check_text("folderquill lane"),
            Err(OutboundFinding::ProtectedTerm),
            "{root}"
        );
        assert_eq!(
            policy.check_text(&format!("at {HOME}/folderquill/src")),
            Err(OutboundFinding::ProjectPath),
            "{root}"
        );
        assert_eq!(
            policy.check_text("pushed by quill-org"),
            Err(OutboundFinding::ProtectedTerm),
            "{root}"
        );
    }
    // The remote parts of the home project itself are still checked.
    let mut policy = empty();
    policy.add_project(
        "home",
        Some(HOME),
        &["git@github.com:dotfiles-org/dots.git".to_string()],
    );
    assert_eq!(
        policy.check_text("pushed by dotfiles-org"),
        Err(OutboundFinding::ProtectedTerm)
    );
    assert_eq!(policy.check_text("home lane"), Ok(()));
}

/// #6871: a project named like a home path segment does not refuse home paths,
/// raw or scrubbed. A foreign project's name, path or a project directory
/// under home still refuse.
#[test]
fn a_project_named_like_a_home_path_segment_does_not_refuse_home_paths() {
    let mut policy = empty();
    policy.add_project("home", Some(HOME), &[]);
    // A project named like the user segment of the home directory.
    policy.add_project("quillwright", Some("/srv/fixtures/quillwright"), &[]);
    policy.add_project("zephyrquill", Some(&format!("{HOME}/zephyrquill")), &[]);
    for text in [
        format!("panicked at {HOME}/src/rsi/crates/x.rs:12"),
        format!("cwd={HOME}"),
        "log at /home/<user>/rsi/target/debug/x.log".to_string(),
        "file:///home/<user>/notes.txt".to_string(),
        "/Users/<user>/Library/Logs/rsi.log".to_string(),
        r"C:\Users\<user>\AppData\rsi.log".to_string(),
        "/home/other-user/build.log".to_string(),
        "my home lane stalled".to_string(),
        "/srv/home/build.log".to_string(),
        format!("file://{HOME}/notes.txt"),
    ] {
        assert_eq!(policy.check_text(&text), Ok(()), "{text}");
        assert_eq!(
            policy.check_gh(
                &args(&["issue", "comment", "1", "--repo", "o/r", "--body-file", "-"]),
                Some(&text)
            ),
            Ok(()),
            "{text}"
        );
    }
    for (text, finding) in [
        ("quillwright stalled", OutboundFinding::ProtectedTerm),
        ("zephyrquill lane", OutboundFinding::ProtectedTerm),
        // A home path and a foreign project's name in one text: the mask is
        // local to the home path, so the name still refuses.
        (
            "panicked at /home/quillwright/src: zephyrquill lane",
            OutboundFinding::ProtectedTerm,
        ),
        ("built ~/zephyrquill again", OutboundFinding::ProtectedTerm),
        ("/home/<user>/zephyrquill/x", OutboundFinding::ProtectedTerm),
        (
            "at /home/quillwright/zephyrquill/src",
            OutboundFinding::ProjectPath,
        ),
    ] {
        assert_eq!(policy.check_text(text), Err(finding), "{text}");
    }
}

/// #6907 item 3: the machine-home pass has the same left boundary as the
/// home-root pass: `/srv/home/<user>/x` is not this machine's home.
#[test]
fn the_machine_home_needs_a_left_boundary() {
    let mut policy = empty();
    policy.add_project("quillwright", Some("/srv/fixtures/quillwright"), &[]);
    for text in [
        "/srv/home/quillwright/x",
        "nfs/home/quillwright/x",
        "mnt:/srv/home/quillwright",
    ] {
        assert_eq!(
            policy.check_text(text),
            Err(OutboundFinding::ProtectedTerm),
            "{text}"
        );
    }
    for text in [
        format!("at {HOME}/x"),
        format!("({HOME}/x)"),
        format!("see:{HOME}"),
        format!("file://{HOME}/x"),
        HOME.to_string(),
    ] {
        assert_eq!(policy.check_text(&text), Ok(()), "{text}");
    }
}

/// #6907 item 4: two roots one character apart both mask.
#[test]
fn adjacent_home_roots_all_mask() {
    let mut policy = empty();
    policy.add_project("home", Some("/srv/fixtures/home"), &[]);
    for text in [
        "/home/<user>:/home/<user>/bin",
        "ls /home /home/<user>",
        "/Users/<user>;/Users/<user>/bin",
        "a /home b /home c",
    ] {
        assert_eq!(policy.check_text(text), Ok(()), "{text}");
    }
    // A real use of the word still refuses.
    assert_eq!(
        policy.check_text("/home/<user>:/home/<user>/bin and my home lane"),
        Err(OutboundFinding::ProtectedTerm)
    );
}

/// The operator's own terms see the raw text: a user name kept on the list
/// still refuses inside a home path.
#[test]
fn operator_terms_still_refuse_inside_home_paths() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join(OPERATOR_LIST_FILE);
    std::fs::write(&list, "quillwright\n").unwrap();
    let policy = OutboundPolicy::load(&list).unwrap().with_home(Some(HOME));
    assert_eq!(policy.operator_terms(), ["quillwright".to_string()]);
    assert_eq!(
        policy.check_text(&format!("at {HOME}/src")),
        Err(OutboundFinding::ProtectedTerm)
    );
}

fn fixture_project(name: &str) -> crate::types::Project {
    let now = chrono::Utc::now();
    crate::types::Project {
        id: uuid::Uuid::new_v4(),
        name: name.into(),
        path: Some(format!("/srv/fixtures/{name}").into()),
        description: None,
        color: crate::types::Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: now,
        updated_at: now,
    }
}

/// #6873: a policy that cannot be built refuses: an unreadable operator list,
/// or a project whose git remotes cannot be read, is an error, never a policy
/// with those terms missing.
#[test]
fn an_unbuildable_policy_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let error = OutboundPolicy::load(dir.path()).unwrap_err();
    assert!(error.contains("nothing was sent"), "{error}");

    let harness = fixture_project("harnessfixture");
    let other = fixture_project("zephyrquill");
    let failing =
        |_: &Path| -> Result<Vec<String>, String> { Err("`git config` exited with 2".into()) };
    let error =
        policy_with_projects(empty(), &[harness.clone(), other], harness.id, &failing).unwrap_err();
    // Exactly the message that names no project: it may be logged.
    assert_eq!(error, remote_probe_refusal("`git config` exited with 2"));
    assert!(error.contains("nothing was sent"), "{error}");

    // The harness is never probed, and a project without a path needs none.
    let mut pathless = fixture_project("pathless");
    pathless.path = None;
    let policy =
        policy_with_projects(empty(), &[harness.clone(), pathless], harness.id, &failing).unwrap();
    assert_eq!(
        policy.check_text("pathless lane"),
        Err(OutboundFinding::ProtectedTerm)
    );
}

/// A removed project directory, or a path that is a file, has no remotes and
/// does not refuse; a repository without remotes has none either.
#[test]
fn remote_probe_of_a_removed_project_directory_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        project_remote_urls(&dir.path().join("removed")),
        Ok(Vec::new())
    );
    let file = dir.path().join("file");
    std::fs::write(&file, "x").unwrap();
    assert_eq!(project_remote_urls(&file), Ok(Vec::new()));
    assert_eq!(project_remote_urls(&file.join("below")), Ok(Vec::new()));
}

fn git_init(dir: &Path) {
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .status()
        .expect("git runs");
    assert!(status.success());
}

/// #6907 item 2: a probe error is a refusal, never an empty remote set: a
/// corrupt `.git/config` (git exits 128) refuses; a repository with no remote
/// is empty.
#[test]
fn remote_probe_refuses_on_a_corrupt_git_config() {
    let dir = tempfile::tempdir().unwrap();
    git_init(dir.path());
    assert_eq!(project_remote_urls(dir.path()), Ok(Vec::new()));
    std::fs::write(dir.path().join(".git/config"), "[remote \"origin\"\n").unwrap();
    assert!(project_remote_urls(dir.path()).is_err());
    // The policy build refuses with the message that names no project.
    let mut project = fixture_project("zephyrquill");
    project.path = Some(dir.path().to_path_buf());
    let error = policy_for_projects_with(&project).unwrap_err();
    assert!(error.contains("nothing was sent"), "{error}");
    assert!(!error.contains("zephyrquill"), "{error}");
}

fn policy_for_projects_with(project: &crate::types::Project) -> Result<OutboundPolicy, String> {
    policy_with_projects(
        empty(),
        std::slice::from_ref(project),
        uuid::Uuid::new_v4(),
        &project_remote_urls,
    )
}

/// #6907 item 2: an unreadable directory (permission denied) is not a removed
/// one: the probe refuses.
#[cfg(unix)]
#[test]
fn remote_probe_refuses_an_unreadable_directory() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    let project = locked.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::metadata(&project).is_ok();
    let result = project_remote_urls(&project);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        // Running as a user the mode does not bind (root): nothing to test.
        return;
    }
    assert!(result.is_err(), "{result:?}");
}

/// #6896: a name before `#N` is a cross-project reference through spaces, a
/// colon or parentheses, not only a single space.
#[test]
fn a_name_and_issue_number_with_two_spaces_is_a_reference() {
    assert!(has_cross_project_reference("regressed in Quillbase  #12"));
}

#[test]
fn a_name_colon_issue_number_is_a_reference() {
    for text in ["tracked in Quillbase: #12", "tracked in quill-svc:#12"] {
        assert!(has_cross_project_reference(text), "{text}");
    }
}

#[test]
fn a_name_and_parenthesised_issue_number_is_a_reference() {
    for text in ["fixed in Quillbase (#12)", "fixed (Quillbase: (#12))"] {
        assert!(has_cross_project_reference(text), "{text}");
    }
}

#[test]
fn prose_before_an_issue_number_is_not_a_reference() {
    for text in [
        "Steps: #3",
        "Note (#12)",
        "Notes:  #4",
        "Fixes: #4 and Closes (#5)",
        "RSI (#12) and Issue: #3",
        "## Steps\n#3 first",
    ] {
        assert!(!has_cross_project_reference(text), "{text}");
    }
}

/// The hub's policy covers every registered project but the harness, with
/// the remote parts the probe reads.
#[test]
fn hub_policy_covers_every_project_but_the_harness() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join(OPERATOR_LIST_FILE);
    std::fs::write(&list, "Marrowfen\n").unwrap();
    let harness = fixture_project("harnessfixture");
    let other = fixture_project("zephyrquill");
    let remotes = |path: &Path| -> Result<Vec<String>, String> {
        Ok(if path.ends_with("zephyrquill") {
            vec!["git@github.com:quill-org/quillbase-core.git".to_string()]
        } else {
            vec!["git@github.com:harness-org/harnessfixture.git".to_string()]
        })
    };
    let policy = policy_with_projects(
        OutboundPolicy::load(&list).unwrap().with_home(Some(HOME)),
        &[harness.clone(), other],
        harness.id,
        &remotes,
    )
    .unwrap();
    assert_eq!(policy.check_text("pushed to harness-org"), Ok(()));
    assert_eq!(
        policy.check_text("pushed to quill-org"),
        Err(OutboundFinding::ProtectedTerm)
    );
    assert_eq!(
        policy.check_text("harnessfixture comment from /srv/fixtures/harnessfixture"),
        Ok(())
    );
    assert_eq!(
        policy.check_text("zephyrquill lane"),
        Err(OutboundFinding::ProtectedTerm)
    );
    assert_eq!(
        policy.check_text("log in /srv/fixtures/zephyrquill/x"),
        Err(OutboundFinding::ProjectPath)
    );
    assert_eq!(
        policy.check_text("for marrowfen"),
        Err(OutboundFinding::ProtectedTerm)
    );
}

#[cfg(unix)]
#[test]
fn a_fifo_at_the_list_path_is_refused_without_blocking_8228() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("outbound-denylist.txt");
    let made = std::process::Command::new("mkfifo")
        .arg(&list)
        .status()
        .unwrap();
    assert!(made.success());
    let (sender, receiver) = std::sync::mpsc::channel();
    let path = list.clone();
    std::thread::spawn(move || sender.send(read_operator_list(&path)).unwrap());
    let read = receiver
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the open returned without a writer");
    assert!(read.unwrap_err().contains("not a regular file"));
}
