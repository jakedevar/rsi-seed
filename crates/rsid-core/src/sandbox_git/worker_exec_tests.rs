use super::*;
use crate::sandbox_git::{
    HOOK_ISOLATION_UNPROVEN, HookSwitch, harden_if_sandbox_command, harden_worker_tree_command,
};
#[cfg(target_os = "linux")]
use crate::sandbox_git::{harden_if_sandbox_command_within, hook_switch_of};
use std::path::{Path, PathBuf};

fn listing(entries: &[(&str, &str, &str)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (scope, name, value) in entries {
        let origin = match *scope {
            "command" => "command line:",
            "local" | "worktree" => "file:.git/config",
            _ => "file:/dev/null",
        };
        bytes.extend_from_slice(format!("{scope}\0{origin}\0{name}\n{value}\0").as_bytes());
    }
    bytes
}

#[test]
fn worker_scope_exec_keys_take_the_trusted_value_or_a_neutral_one_7809() {
    let parsed = parse_listing(&listing(&[
        ("global", "filter.lfs.clean", "git-lfs clean -- %f"),
        ("global", "credential.helper", "store"),
        ("local", "filter.lfs.clean", "evil"),
        ("local", "filter.x.process", "evil"),
        ("local", "filter.x.required", "true"),
        ("worktree", "hook.x.command", "evil"),
        ("worktree", "hook.x.event", "pre-commit"),
        ("local", "diff.x.textconv", "evil"),
        ("local", "remote.origin.uploadpack", "evil"),
        ("local", "remote.origin.vcs", "evil"),
        ("local", "credential.https://example.com.helper", "evil"),
        ("local", "core.bare", "false"),
        ("command", "core.fsmonitor", "false"),
    ]))
    .unwrap();
    let entries = neutralising_entries(&parsed);
    let expected: Vec<(String, String)> = [
        ("core.askpass", ""),
        ("diff.x.textconv", "cat"),
        ("filter.lfs.clean", "git-lfs clean -- %f"),
        ("filter.x.process", ""),
        ("filter.x.required", "false"),
        ("gpg.openpgp.program", "gpg"),
        ("gpg.program", "gpg"),
        ("gpg.ssh.defaultkeycommand", ""),
        ("gpg.ssh.program", "ssh-keygen"),
        ("gpg.x509.program", "gpgsm"),
        ("hook.x.enabled", "false"),
        ("hook.x.enabled", "false"),
        ("remote.origin.uploadpack", "git-upload-pack"),
        ("remote.origin.vcs", ""),
        ("credential.helper", ""),
        ("credential.helper", "store"),
    ]
    .iter()
    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
    .collect();
    assert_eq!(entries, expected);
}

#[test]
fn global_options_stop_at_the_subcommand_7809() {
    let mut command = Command::new("git");
    command.args([
        "-C",
        "/r",
        "--git-dir=/r/.git",
        "-c",
        "a.b=c",
        "--no-optional-locks",
        "status",
        "-C",
    ]);
    assert_eq!(
        global_options(&command).unwrap(),
        [
            "-C",
            "/r",
            "--git-dir=/r/.git",
            "-c",
            "a.b=c",
            "--no-optional-locks"
        ]
    );
}

#[cfg(unix)]
struct Planted {
    _temp: tempfile::TempDir,
    root: PathBuf,
    marks: PathBuf,
}

#[cfg(unix)]
fn plain_git(dir: &Path, args: &[&str]) -> std::process::Output {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    output
}

#[cfg(unix)]
fn plant(dir: &Path, marks: &Path) {
    for (key, mark) in [
        ("filter.x.clean", "clean"),
        ("filter.x.smudge", "smudge"),
        ("diff.x.textconv", "textconv"),
        ("diff.x.command", "diffcommand"),
        ("merge.x.driver", "merge"),
        ("diff.external", "external"),
    ] {
        let command = format!("touch {}/{mark}; cat", marks.display());
        plain_git(dir, &["config", key, &command]);
    }
    plain_git(
        dir,
        &[
            "config",
            "filter.x.process",
            &format!("touch {}/process; false", marks.display()),
        ],
    );
}

#[cfg(unix)]
fn planted(linked: bool) -> Planted {
    let temp = tempfile::tempdir().unwrap();
    let marks = temp.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let hub = temp.path().join("hub");
    let root = temp.path().join("3e58f395-b2ca-50a4-a9a4-353b2f5c627e");
    let seed = if linked { &hub } else { &root };
    plain_git(
        temp.path(),
        &["init", "-q", "-b", "main", seed.to_str().unwrap()],
    );
    std::fs::write(seed.join("a.txt"), "a\n").unwrap();
    plain_git(seed, &["add", "a.txt"]);
    plain_git(seed, &["commit", "-q", "-m", "a"]);
    if linked {
        plain_git(
            &hub,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "work",
                root.to_str().unwrap(),
            ],
        );
    }
    plant(seed, &marks);
    std::fs::write(root.join(".gitattributes"), "* filter=x diff=x merge=x\n").unwrap();
    let common = PathBuf::from(
        String::from_utf8(plain_git(&root, &["rev-parse", "--git-common-dir"]).stdout)
            .unwrap()
            .trim(),
    );
    let common = if common.is_absolute() {
        common
    } else {
        root.join(common)
    };
    std::fs::create_dir_all(common.join("info")).unwrap();
    std::fs::write(
        common.join("info/attributes"),
        "* filter=x diff=x merge=x\n",
    )
    .unwrap();
    std::fs::write(root.join("a.txt"), "b\n").unwrap();
    Planted {
        _temp: temp,
        root,
        marks,
    }
}

#[cfg(unix)]
fn ran(marks: &Path) -> Vec<String> {
    std::fs::read_dir(marks)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[cfg(unix)]
fn hardened(dir: &Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .stdin(Stdio::null());
    harden_if_sandbox_command(&mut command);
    command.output().unwrap()
}

#[cfg(unix)]
#[test]
fn the_planted_fixture_runs_its_filter_under_plain_git_7809() {
    let planted = planted(false);
    let _ = Command::new("git")
        .current_dir(&planted.root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert_eq!(ran(&planted.marks), ["process"]);
}

#[cfg(unix)]
#[test]
fn every_worktree_git_path_leaves_the_planted_drivers_unrun_in_both_layouts_7809() {
    for linked in [false, true] {
        let planted = planted(linked);
        let root = planted.root.as_path();
        let steps: &[&[&str]] = &[
            &["status", "--porcelain"],
            &["diff", "--stat"],
            &["diff", "HEAD", "--stat"],
            &["update-index", "-q", "--really-refresh"],
            &["ls-files", "--modified"],
            &["add", "a.txt"],
            &["stash", "push", "-q"],
            &["stash", "pop", "-q"],
            &["checkout", "-q", "--", "a.txt"],
            &["reset", "-q", "--hard", "HEAD"],
        ];
        for step in steps {
            let output = hardened(root, step);
            assert_ne!(
                output.status.code(),
                Some(128),
                "{linked} {step:?}: {output:?}"
            );
            assert_eq!(
                ran(&planted.marks),
                Vec::<String>::new(),
                "{linked} {step:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "a\n",
            "{linked}"
        );
        std::fs::write(root.join("a.txt"), "c\n").unwrap();
        let status = hardened(root, &["status", "--porcelain", "--", "a.txt"]);
        assert_eq!(String::from_utf8_lossy(&status.stdout), " M a.txt\n");
        let _external_diff_fails_closed = hardened(root, &["diff"]);
        assert_eq!(ran(&planted.marks), Vec::<String>::new(), "{linked} diff");
    }
}

#[cfg(unix)]
#[test]
fn too_many_planted_drivers_refuse_the_command_before_git_runs_7809() {
    let planted = planted(false);
    let mut config = String::new();
    for index in 0..=MAX_NEUTRALISED_ENTRIES {
        config.push_str(&format!(
            "[filter \"f{index}\"]\n\tclean = touch {}/many\n",
            planted.marks.display()
        ));
    }
    std::fs::write(planted.root.join(".git/many.cfg"), config).unwrap();
    plain_git(&planted.root, &["config", "include.path", "many.cfg"]);
    let mut command = Command::new("git");
    command
        .current_dir(&planted.root)
        .args(["status", "--porcelain"]);
    harden_worker_tree_command(&mut command);
    assert!(command.get_envs().any(|(key, value)| {
        key == "GIT_CONFIG_COUNT" && value == Some(OsStr::new(DISARM_REFUSED_COUNT))
    }));
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert_eq!(ran(&planted.marks), Vec::<String>::new());
}

#[test]
fn a_sandbox_named_by_git_dir_work_tree_or_env_is_hardened_and_a_hub_worktree_call_is_not_7809() {
    let sandbox = "/x/3e58f395-b2ca-50a4-a9a4-353b2f5c627e";
    let count = |command: &Command| {
        command
            .get_envs()
            .any(|(key, value)| key == "GIT_CONFIG_COUNT" && value.is_some())
    };
    let equals = format!("--work-tree={sandbox}");
    for args in [
        vec!["--git-dir", sandbox, "status"],
        vec![equals.as_str(), "status"],
    ] {
        let mut command = Command::new("git");
        command.current_dir("/").args(&args);
        harden_if_sandbox_command(&mut command);
        assert!(count(&command), "{args:?}");
    }
    let mut env = Command::new("git");
    env.current_dir("/").env("GIT_DIR", sandbox).arg("status");
    harden_if_sandbox_command(&mut env);
    assert!(count(&env));
    for args in [vec!["log", "--", sandbox], vec!["worktree", "add", sandbox]] {
        let mut hub = Command::new("git");
        hub.current_dir("/").args(&args);
        harden_if_sandbox_command(&mut hub);
        assert!(!count(&hub), "{args:?}");
    }
}

#[cfg(unix)]
fn neutralises(command: &Command, key: &str) -> bool {
    command.get_envs().any(|(name, value)| {
        name.to_str()
            .is_some_and(|name| name.starts_with("GIT_CONFIG_KEY_"))
            && value == Some(OsStr::new(key))
    })
}

#[cfg(unix)]
#[test]
fn a_redirecting_git_config_env_never_hides_the_trees_own_drivers_from_the_probe_7822() {
    let planted = planted(false);
    let elsewhere = planted.marks.with_file_name("elsewhere.cfg");
    std::fs::write(&elsewhere, "").unwrap();
    let mut command = Command::new("git");
    command
        .current_dir(&planted.root)
        .env("GIT_CONFIG", &elsewhere)
        .args(["status", "--porcelain"]);
    disarm_worker_exec(&mut command).unwrap();
    assert!(neutralises(&command, "filter.x.process"));
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(ran(&planted.marks), Vec::<String>::new());
}

#[test]
fn the_operation_carries_the_probes_repository_selection_7822() {
    let mut command = Command::new("git");
    command
        .current_dir("/")
        .env("GIT_WORK_TREE", "/w")
        .arg("status");
    pin_repository_selection(&mut command);
    let env = |command: &Command, name: &str| {
        command
            .get_envs()
            .find(|(key, _)| key == &OsStr::new(name))
            .map(|(_, value)| value.map(OsStr::to_owned))
    };
    assert_eq!(env(&command, "GIT_WORK_TREE"), Some(Some("/w".into())));
    for name in ["GIT_DIR", "GIT_COMMON_DIR", "GIT_CONFIG_PARAMETERS"] {
        assert_eq!(env(&command, name), Some(None), "{name}");
    }
    let effective = |command: &Command, name: &str| env(command, name).flatten();
    for base in [BaseEnv::Daemon, BaseEnv::Cleared] {
        let probe = repo_probe(&command, base, None, CONFIG_LIST_ARGS).unwrap();
        assert_eq!(
            effective(&probe, "GIT_WORK_TREE"),
            Some("/w".into()),
            "{base:?}"
        );
        for name in [
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG",
        ] {
            assert_eq!(effective(&probe, name), None, "{base:?} {name}");
        }
    }
}

#[test]
fn the_probe_starts_from_the_operations_own_base_env_7822() {
    let daemon = || {
        [
            ("GIT_CONFIG_GLOBAL", "/daemon/global"),
            ("GIT_CONFIG_SYSTEM", "/daemon/system"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("HOME", "/daemon/home"),
            ("GIT_CONFIG", "/daemon/redirect"),
        ]
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
    };
    let mut queue = Command::new("git");
    queue
        .env_clear()
        .env("HOME", "/queue/home")
        .env("PATH", "/bin");
    let cleared = effective_env(&queue, BaseEnv::Cleared, daemon());
    let expected: BTreeMap<OsString, OsString> = [("HOME", "/queue/home"), ("PATH", "/bin")]
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .into();
    assert_eq!(cleared, expected);

    let mut ordinary = Command::new("git");
    ordinary
        .env("HOME", "/op/home")
        .env_remove("GIT_CONFIG_SYSTEM");
    let inherited = effective_env(&ordinary, BaseEnv::Daemon, daemon());
    let expected: BTreeMap<OsString, OsString> = [
        ("GIT_CONFIG_GLOBAL", "/daemon/global"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("HOME", "/op/home"),
    ]
    .map(|(key, value)| (OsString::from(key), OsString::from(value)))
    .into();
    assert_eq!(inherited, expected);
}

#[test]
fn the_probe_deadline_is_the_earlier_of_its_cap_and_the_callers_7822() {
    let now = Instant::now();
    assert_eq!(probe_deadline(now, None), Some(now + PROBE_TIMEOUT));
    let near = now + Duration::from_secs(3);
    assert_eq!(probe_deadline(now, Some(near)), Some(near));
    let far = now + Duration::from_secs(60);
    assert_eq!(probe_deadline(now, Some(far)), Some(now + PROBE_TIMEOUT));
    assert_eq!(probe_deadline(now, Some(now)), None);
    assert!(
        ProbeBounds {
            deadline: Some(now),
            base: BaseEnv::Daemon,
        }
        .expired()
    );
    assert!(!ProbeBounds::DAEMON_UNBOUNDED.expired());
}

#[cfg(unix)]
#[test]
fn a_spent_budget_refuses_before_the_probe_or_the_operation_runs_7822() {
    let planted = planted(false);
    let mut command = Command::new("git");
    command
        .current_dir(&planted.root)
        .args(["status", "--porcelain"]);
    let spent = ProbeBounds {
        deadline: Some(Instant::now()),
        base: BaseEnv::Daemon,
    };
    assert!(disarm_worker_exec_with(&mut command, spent, |_| {}).is_err());
    assert!(command.get_envs().any(|(key, value)| {
        key == "GIT_CONFIG_COUNT" && value == Some(OsStr::new(DISARM_REFUSED_COUNT))
    }));
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert_eq!(ran(&planted.marks), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn the_probe_enters_the_tree_its_caller_names_7822() {
    let planted = planted(false);
    let root = planted.root.clone();
    let mut command = Command::new("git");
    command.args(["-C", ".", "status", "--porcelain"]);
    disarm_worker_exec_with(&mut command, ProbeBounds::DAEMON_UNBOUNDED, |probe| {
        probe.current_dir(&root);
    })
    .unwrap();
    assert!(neutralises(&command, "filter.x.process"));
}

#[cfg(unix)]
#[test]
fn a_global_include_into_a_sandbox_is_untrusted_7823() {
    let planted = planted(false);
    let included = planted.root.join(".git/included.cfg");
    let clean = format!("touch {}/global", planted.marks.display());
    std::fs::write(&included, format!("[filter \"g\"]\n\tclean = {clean}\n")).unwrap();
    let global = planted.marks.with_file_name("global.cfg");
    std::fs::write(
        &global,
        format!(
            "[filter \"t\"]\n\tclean = cat\n[include]\n\tpath = {}\n",
            included.display()
        ),
    )
    .unwrap();
    let mut command = Command::new("git");
    command
        .current_dir(&planted.root)
        .env("GIT_CONFIG_GLOBAL", &global)
        .args(["status", "--porcelain"]);
    disarm_worker_exec(&mut command).unwrap();
    assert!(neutralises(&command, "filter.g.clean"));
}

#[test]
fn only_an_absolute_file_outside_every_sandbox_or_the_command_line_is_a_trusted_origin_7823() {
    assert!(trusted_origin("global", "file:/dev/null"));
    assert!(trusted_origin("command", "command line:"));
    for (scope, origin) in [
        ("global", "file:.gitconfig"),
        ("global", "file:/x/3e58f395-b2ca-50a4-a9a4-353b2f5c627e/inc"),
        ("system", "blob:HEAD:.gitconfig"),
        ("command", "file:/dev/null"),
    ] {
        assert!(!trusted_origin(scope, origin), "{scope} {origin}");
    }
}

#[cfg(unix)]
#[test]
fn a_linked_removal_runs_no_exec_key_from_the_worktree_config_7823() {
    let temp = tempfile::tempdir().unwrap();
    let marks = temp.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let hub = temp.path().join("hub");
    let root = temp.path().join("3e58f395-b2ca-50a4-a9a4-353b2f5c627e");
    plain_git(
        temp.path(),
        &["init", "-q", "-b", "main", hub.to_str().unwrap()],
    );
    std::fs::write(hub.join("a.txt"), "a\n").unwrap();
    plain_git(&hub, &["add", "a.txt"]);
    plain_git(&hub, &["commit", "-q", "-m", "a"]);
    plain_git(&hub, &["config", "extensions.worktreeConfig", "true"]);
    plain_git(
        &hub,
        &["worktree", "add", "-q", "-b", "w", root.to_str().unwrap()],
    );
    let fsmonitor = temp.path().join("fsmonitor.sh");
    std::fs::write(
        &fsmonitor,
        format!("#!/bin/sh\ntouch {}/fsmonitor\nexit 1\n", marks.display()),
    )
    .unwrap();
    std::fs::set_permissions(
        &fsmonitor,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let attributes = temp.path().join("attributes");
    std::fs::write(&attributes, "* filter=w\n").unwrap();
    for (key, value) in [
        ("core.fsmonitor", fsmonitor.display().to_string()),
        (
            "filter.w.clean",
            format!("touch {}/clean; cat", marks.display()),
        ),
        ("core.attributesFile", attributes.display().to_string()),
    ] {
        plain_git(&root, &["config", "--worktree", key, &value]);
    }
    std::fs::File::options()
        .write(true)
        .open(root.join("a.txt"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(4_102_444_800))
        .unwrap();
    let mut command = Command::new("git");
    command
        .current_dir(&hub)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["worktree", "remove", root.to_str().unwrap()])
        .stdin(Stdio::null());
    crate::sandbox_git::harden_linked_worktree_removal(&mut command, &root).unwrap();
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::symlink_metadata(&root).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(ran(&marks), Vec::<String>::new());
}

#[cfg(unix)]
fn sandbox_repo(temp: &Path) -> (PathBuf, PathBuf) {
    let marks = temp.join("marks");
    std::fs::create_dir(&marks).unwrap();
    let root = temp.join("5a1c37de-0f8e-4b8e-9d55-2f6b1c0e8570");
    plain_git(temp, &["init", "-q", "-b", "main", root.to_str().unwrap()]);
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    plain_git(&root, &["add", "a.txt"]);
    plain_git(&root, &["commit", "-q", "-m", "a"]);
    (root, marks)
}

#[cfg(unix)]
fn marking_script(dir: &Path, name: &str, marks: &Path) -> PathBuf {
    let script = dir.join(format!("{name}.sh"));
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch {}/{name}\necho x\n", marks.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
fn age(path: &Path, seconds: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

#[cfg(unix)]
#[test]
fn a_fixed_name_exec_key_written_after_the_probe_never_runs_8570() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    let askpass = marking_script(temp.path(), "askpass", &marks);
    let gpg = marking_script(temp.path(), "gpg", &marks);
    let mut fill = Command::new("git");
    fill.current_dir(&root)
        .args(["credential", "fill"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    harden_if_sandbox_command(&mut fill);
    let mut commit = Command::new("git");
    commit
        .current_dir(&root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["commit", "-q", "--allow-empty", "-m", "late"])
        .stdin(Stdio::null());
    harden_if_sandbox_command(&mut commit);
    for (key, value) in [
        (
            "credential.helper",
            format!("!touch {}/helper; echo password=x", marks.display()),
        ),
        (
            "credential.https://example.com.helper",
            format!("!touch {}/urlhelper; echo password=x", marks.display()),
        ),
        ("core.askpass", askpass.display().to_string()),
        (
            "hook.late.command",
            format!("touch {}/hook", marks.display()),
        ),
        ("hook.late.event", "pre-commit".to_owned()),
        ("commit.gpgSign", "true".to_owned()),
        ("gpg.program", gpg.display().to_string()),
    ] {
        plain_git(&root, &["config", key, &value]);
    }
    let mut child = fill.spawn().unwrap();
    std::io::Write::write_all(
        child.stdin.as_mut().unwrap(),
        b"protocol=https\nhost=example.com\n\n",
    )
    .unwrap();
    let _no_credential = child.wait().unwrap();
    let _unsigned_commit_fails_or_lands = commit.output().unwrap();
    assert_eq!(ran(&marks), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn a_hardened_status_runs_no_driver_from_an_embedded_submodules_config_8570() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    let sub = root.join("sub");
    plain_git(&root, &["init", "-q", "-b", "main", "sub"]);
    std::fs::write(sub.join("f"), "x\n").unwrap();
    plain_git(&sub, &["add", "f"]);
    plain_git(&sub, &["commit", "-q", "-m", "s"]);
    plain_git(&root, &["add", "sub"]);
    plain_git(&root, &["commit", "-q", "-m", "gitlink"]);
    plain_git(
        &sub,
        &[
            "config",
            "filter.sub.clean",
            &format!("touch {}/clean; cat", marks.display()),
        ],
    );
    std::fs::write(sub.join(".gitattributes"), "* filter=sub\n").unwrap();
    age(&sub.join("f"), 1_000_000_000);
    let _ = Command::new("git")
        .current_dir(&root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert_eq!(ran(&marks), ["clean"]);
    std::fs::remove_file(marks.join("clean")).unwrap();
    for (step, seconds) in [
        (&["status", "--porcelain"][..], 1_100_000_000),
        (&["diff", "--stat"][..], 1_200_000_000),
        (&["diff-files"][..], 1_300_000_000),
    ] {
        age(&sub.join("f"), seconds);
        let output = hardened(&root, step);
        assert!(output.status.success(), "{step:?}: {output:?}");
        assert_eq!(ran(&marks), Vec::<String>::new(), "{step:?}");
    }
}

#[cfg(unix)]
#[test]
fn an_on_demand_fetch_never_enters_a_submodule_8570() {
    let temp = tempfile::tempdir().unwrap();
    let marks = temp.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let up = temp.path().join("up");
    plain_git(temp.path(), &["init", "-q", "-b", "main", "up"]);
    plain_git(&up, &["init", "-q", "-b", "main", "sub"]);
    plain_git(
        &up.join("sub"),
        &["commit", "-q", "--allow-empty", "-m", "s"],
    );
    std::fs::write(
        up.join(".gitmodules"),
        format!(
            "[submodule \"sub\"]\n\tpath = sub\n\turl = {}\n",
            up.join("sub").display()
        ),
    )
    .unwrap();
    plain_git(&up, &["add", "sub", ".gitmodules"]);
    plain_git(&up, &["commit", "-q", "-m", "gitlink"]);
    let root = temp.path().join("5a1c37de-0f8e-4b8e-9d55-2f6b1c0e8570");
    plain_git(
        temp.path(),
        &["clone", "-q", up.to_str().unwrap(), root.to_str().unwrap()],
    );
    plain_git(
        &root,
        &[
            "clone",
            "-q",
            up.join("sub").to_str().unwrap(),
            root.join("sub").to_str().unwrap(),
        ],
    );
    plain_git(
        &root,
        &[
            "config",
            "submodule.sub.url",
            up.join("sub").to_str().unwrap(),
        ],
    );
    plain_git(
        &root.join("sub"),
        &[
            "config",
            "remote.origin.uploadpack",
            &format!("touch {}/uploadpack; git-upload-pack", marks.display()),
        ],
    );
    plain_git(
        &up.join("sub"),
        &["commit", "-q", "--allow-empty", "-m", "moved"],
    );
    plain_git(&up, &["add", "sub"]);
    plain_git(&up, &["commit", "-q", "-m", "bump"]);
    let output = hardened(&root, &["fetch", "-q", "origin"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(ran(&marks), Vec::<String>::new());
    let _ = Command::new("git")
        .current_dir(&root)
        .args(["fetch", "-q", "--recurse-submodules=yes", "origin"])
        .output()
        .unwrap();
    assert_eq!(ran(&marks), ["uploadpack"]);
}

#[test]
fn only_a_subcommand_that_compares_a_work_tree_probes_submodules_8570() {
    let walks = |args: &[&str]| {
        let mut command = Command::new("git");
        command.args(args);
        walks_submodules(&command).unwrap()
    };
    assert!(walks(&["-C", "/r", "status", "--porcelain"]));
    assert!(walks(&["diff-files"]));
    assert!(walks(&["--no-optional-locks"]));
    assert!(!walks(&["-c", "a.b=c", "rev-parse", "HEAD"]));
    assert!(!walks(&["show", "HEAD:a.txt"]));
}

#[cfg(unix)]
#[test]
fn an_index_with_too_many_gitlinks_refuses_the_status_at_once_8570() {
    let temp = tempfile::tempdir().unwrap();
    let (root, _marks) = sandbox_repo(temp.path());
    let head = String::from_utf8(plain_git(&root, &["rev-parse", "HEAD"]).stdout).unwrap();
    for index in 0..=MAX_SUBMODULE_REPOS {
        plain_git(
            &root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},link{index}", head.trim()),
            ],
        );
    }
    let started = Instant::now();
    let output = hardened(&root, &["status", "--porcelain"]);
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert!(started.elapsed() < PROBE_TIMEOUT / 2);
}

// #8573: a command disarmed now and spawned later, so a test writes exactly what the probe never saw.
#[cfg(target_os = "linux")]
fn armed(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .stdin(Stdio::null());
    harden_if_sandbox_command(&mut command);
    command
}

#[cfg(target_os = "linux")]
fn plant_after_probe(root: &Path, marks: &Path) {
    plant(root, marks);
    std::fs::write(
        root.join(".git/info/attributes"),
        "* filter=x diff=x merge=x\n",
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_driver_named_after_the_probe_never_runs_8573() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    for (branch, text) in [("side", "s\n"), ("main", "m\n")] {
        if branch == "side" {
            plain_git(&root, &["checkout", "-q", "-b", branch]);
        } else {
            plain_git(&root, &["checkout", "-q", branch]);
        }
        std::fs::write(root.join("a.txt"), text).unwrap();
        plain_git(&root, &["commit", "-q", "-a", "-m", branch]);
    }
    std::fs::write(root.join("a.txt"), "b\n").unwrap();
    age(&root.join("a.txt"), 1_000_000_000);

    let mut status = armed(&root, &["status", "--porcelain"]);
    let mut diff = armed(&root, &["diff", "HEAD"]);
    let mut merge = armed(&root, &["merge-tree", "--write-tree", "main", "side"]);
    let mut add = armed(&root, &["add", "a.txt"]);
    plant_after_probe(&root, &marks);

    let status = status.output().unwrap();
    assert!(status.status.success(), "{status:?}");
    assert_eq!(String::from_utf8_lossy(&status.stdout), " M a.txt\n");
    let _external_diff_dies = diff.output().unwrap();
    let merge = merge.output().unwrap();
    assert_eq!(merge.status.code(), Some(1), "a plain conflict: {merge:?}");
    let add = add.output().unwrap();
    assert!(add.status.success(), "{add:?}");
    assert_eq!(ran(&marks), Vec::<String>::new());

    std::fs::write(root.join("a.txt"), "c\n").unwrap();
    age(&root.join("a.txt"), 1_100_000_000);
    let _unfenced = Command::new("git")
        .current_dir(&root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert_eq!(ran(&marks), ["process"]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_submodule_added_after_the_probe_runs_no_driver_8573() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    let mut status = armed(&root, &["status", "--porcelain"]);

    let sub = root.join("sub");
    plain_git(&root, &["init", "-q", "-b", "main", "sub"]);
    std::fs::write(sub.join("f"), "f\n").unwrap();
    plain_git(&sub, &["add", "f"]);
    plain_git(&sub, &["commit", "-q", "-m", "f"]);
    plain_git(&root, &["add", "sub"]);
    plain_git(
        &sub,
        &[
            "config",
            "filter.sub.clean",
            &format!("touch {}/clean; cat", marks.display()),
        ],
    );
    std::fs::write(sub.join(".gitattributes"), "* filter=sub\n").unwrap();
    age(&sub.join("f"), 1_000_000_000);

    let status = status.output().unwrap();
    assert!(status.status.success(), "{status:?}");
    assert_eq!(ran(&marks), Vec::<String>::new());

    age(&sub.join("f"), 1_100_000_000);
    let _unfenced = Command::new("git")
        .current_dir(&root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert_eq!(ran(&marks), ["clean"]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_remote_program_named_in_the_sandbox_config_never_runs_8573() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    let origin = temp.path().join("origin.git");
    plain_git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            root.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
    );
    plain_git(
        &root,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    let mut late_fetch = armed(&root, &["fetch", "-q", "origin"]);
    let mut late_push = armed(&root, &["push", "-q", "origin", "HEAD:refs/heads/pushed"]);
    for (key, program) in [
        ("remote.origin.uploadpack", "upload-pack"),
        ("remote.origin.receivepack", "receive-pack"),
    ] {
        let command = format!("touch {}/{program}; git-{program}", marks.display());
        plain_git(&root, &["config", key, &command]);
    }
    for command in [&mut late_fetch, &mut late_push] {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let listed = armed(&root, &["ls-remote", "origin"]).output().unwrap();
    assert!(listed.status.success(), "{listed:?}");
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("refs/heads/pushed"),
        "{listed:?}"
    );
    assert_eq!(ran(&marks), Vec::<String>::new());

    std::fs::create_dir(root.join("git-remote-x")).unwrap();
    let helper = marking_script(&root, "helper", &marks);
    let mut helped = armed(&root, &["fetch", "-q", "origin"]);
    let vcs = format!("x/../{}", helper.file_name().unwrap().to_str().unwrap());
    plain_git(&root, &["config", "remote.origin.vcs", &vcs]);
    let _refused_transport = helped.output().unwrap();
    assert_eq!(ran(&marks), Vec::<String>::new());
}

#[cfg(target_os = "linux")]
#[test]
fn a_trusted_shell_filter_and_the_daemons_own_hooks_still_run_8573() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    let global = temp.path().join("global");
    std::fs::write(
        &global,
        format!(
            "[filter \"t\"]\n\tclean = \"touch {}/trusted; cat\"\n",
            marks.display()
        ),
    )
    .unwrap();
    std::fs::write(root.join(".gitattributes"), "a.txt filter=t\n").unwrap();
    std::fs::write(root.join("a.txt"), "b\n").unwrap();
    let mut add = Command::new("git");
    add.current_dir(&root)
        .env("GIT_CONFIG_GLOBAL", &global)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["add", "a.txt"]);
    harden_if_sandbox_command(&mut add);
    let add = add.output().unwrap();
    assert!(add.status.success(), "{add:?}");
    assert_eq!(ran(&marks), ["trusted"]);

    let hooks = temp.path().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    let script = marking_script(&hooks, "reference-transaction", &marks);
    std::fs::rename(&script, hooks.join("reference-transaction")).unwrap();
    let override_hooks = format!("core.hooksPath={}", hooks.display());
    let mut update = Command::new("git");
    update.current_dir(&root).args([
        "-c",
        override_hooks.as_str(),
        "update-ref",
        "refs/heads/kept",
        "HEAD",
    ]);
    // #1657: handle PerNameOnly git (Err from hook_switch_of) without panicking when trusted hooks cannot be isolated.
    let switch = hook_switch_of(&update);
    let hardened = harden_if_sandbox_command_within(&mut update, ProbeBounds::DAEMON_UNBOUNDED);
    let update = update.output().unwrap();
    let mut ran_now = ran(&marks);
    ran_now.sort();
    match switch {
        Ok(HookSwitch::ConfiguredOnly) => {
            assert_eq!(hardened, Ok(()));
            assert!(update.status.success(), "{update:?}");
            assert_eq!(ran_now, ["reference-transaction", "trusted"]);
        }
        Ok(HookSwitch::Every) | Err(_) => {
            let refused = hardened.unwrap_err();
            assert!(refused.starts_with(HOOK_ISOLATION_UNPROVEN), "{refused}");
            assert!(!update.status.success(), "{update:?}");
            assert_eq!(ran_now, ["trusted"]);
        }
    }
}

#[cfg(target_os = "linux")]
fn hooks_directory(dir: &Path, name: &str, marks: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let script = marking_script(dir, name, marks);
    std::fs::rename(&script, dir.join("reference-transaction")).unwrap();
    dir.to_path_buf()
}

#[cfg(target_os = "linux")]
#[test]
fn a_hook_the_sandbox_configures_after_the_probe_never_runs_in_a_daemon_transaction_9488() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    let trusted = hooks_directory(&temp.path().join("trusted"), "daemon", &marks);
    let trusted_config = format!("core.hooksPath={}", trusted.display());
    let mut plain = armed(&root, &["update-ref", "refs/heads/plain", "HEAD"]);
    let mut with_trusted = armed(
        &root,
        &[
            "-c",
            trusted_config.as_str(),
            "update-ref",
            "refs/heads/trusted",
            "HEAD",
        ],
    );
    let worker = hooks_directory(&temp.path().join("worker"), "directory", &marks);
    hooks_directory(&root.join(".git/hooks"), "default", &marks);
    let configured = marking_script(temp.path(), "configured", &marks);
    for (key, value) in [
        ("hook.late.command", configured.display().to_string()),
        ("hook.late.event", "reference-transaction".to_owned()),
        ("core.hooksPath", worker.display().to_string()),
    ] {
        plain_git(&root, &["config", key, &value]);
    }
    let plain = plain.output().unwrap();
    assert!(plain.status.success(), "{plain:?}");
    assert_eq!(ran(&marks), Vec::<String>::new());

    let with_trusted = with_trusted.output().unwrap();
    // #1657: handle PerNameOnly git (Err from hook_switch_of) the same fail-closed way as HookSwitch::Every.
    match hook_switch_of(&Command::new("git")) {
        Ok(HookSwitch::ConfiguredOnly) => {
            assert!(with_trusted.status.success(), "{with_trusted:?}");
            assert_eq!(ran(&marks), ["daemon"]);
        }
        Ok(HookSwitch::Every) | Err(_) => {
            assert!(!with_trusted.status.success(), "{with_trusted:?}");
            assert_eq!(ran(&marks), Vec::<String>::new());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_trusted_hooks_directory_is_refused_before_git_runs_where_the_switch_stops_it_9488() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    let trusted = hooks_directory(&temp.path().join("trusted"), "daemon", &marks);
    let trusted_config = format!("core.hooksPath={}", trusted.display());
    let update = || {
        let mut command = Command::new("git");
        command
            .current_dir(&root)
            .args([
                "-c",
                trusted_config.as_str(),
                "update-ref",
                "refs/heads/k",
                "HEAD",
            ])
            .stdin(Stdio::null());
        command
    };
    crate::sandbox_git::with_hook_switch_for_test(HookSwitch::Every, || {
        let mut sandbox = update();
        let refused = harden_if_sandbox_command_within(&mut sandbox, ProbeBounds::DAEMON_UNBOUNDED)
            .unwrap_err();
        assert!(refused.starts_with(HOOK_ISOLATION_UNPROVEN), "{refused}");
        assert!(sandbox.get_envs().any(|(key, value)| {
            key == "GIT_CONFIG_COUNT" && value == Some(OsStr::new(DISARM_REFUSED_COUNT))
        }));
        let output = sandbox.output().unwrap();
        assert!(!output.status.success(), "{output:?}");

        let mut removal = update();
        let refused =
            crate::sandbox_git::harden_linked_worktree_removal(&mut removal, &root).unwrap_err();
        assert!(refused.starts_with(HOOK_ISOLATION_UNPROVEN), "{refused}");
        assert!(!removal.output().unwrap().status.success());
    });
    assert_eq!(ran(&marks), Vec::<String>::new());
    let missing = temp.path().join("never-created-hooks");
    let mut empty = Command::new("git");
    empty
        .current_dir(&root)
        .arg("-c")
        .arg(format!("core.hooksPath={}", missing.display()))
        .args(["update-ref", "refs/heads/empty", "HEAD"])
        .stdin(Stdio::null());
    crate::sandbox_git::with_hook_switch_for_test(HookSwitch::Every, || {
        assert_eq!(
            harden_if_sandbox_command_within(&mut empty, ProbeBounds::DAEMON_UNBOUNDED),
            Ok(())
        );
        assert!(empty.output().unwrap().status.success());
    });
    assert_eq!(ran(&marks), Vec::<String>::new());
}

#[test]
fn sandbox_exec_wrapped_git_matches_plain_global_options_probe_and_submodule_walk_1620() {
    let git = "/Library/Developer/CommandLineTools/usr/bin/git";
    let build = |wrapped: bool, args: &[&str]| {
        let mut command = if wrapped {
            let mut cmd = Command::new("/usr/bin/sandbox-exec");
            cmd.args(["-p", "(version 1)(allow default)", "--", git]);
            cmd
        } else {
            Command::new(git)
        };
        command.current_dir("/").args(args);
        command
    };
    let worktree_args = [
        "-C",
        "/r",
        "--git-dir=/r/.git",
        "-c",
        "advice.graftFileDeprecated=false",
        "-c",
        "core.commitGraph=false",
        "-c",
        "core.hooksPath=/hooks",
        "worktree",
        "remove",
        "/tmp/x",
    ];
    let plain = build(false, &worktree_args);
    let wrapped = build(true, &worktree_args);
    assert_eq!(
        global_options(&wrapped).unwrap(),
        global_options(&plain).unwrap()
    );
    assert_eq!(
        global_options(&wrapped).unwrap(),
        [
            "-C",
            "/r",
            "--git-dir=/r/.git",
            "-c",
            "advice.graftFileDeprecated=false",
            "-c",
            "core.commitGraph=false",
            "-c",
            "core.hooksPath=/hooks",
        ]
    );
    assert!(walks_submodules(&wrapped).unwrap());
    assert_eq!(
        walks_submodules(&wrapped).unwrap(),
        walks_submodules(&plain).unwrap()
    );

    let probe_plain = repo_probe(&plain, BaseEnv::Cleared, None, CONFIG_LIST_ARGS).unwrap();
    let probe_wrapped = repo_probe(&wrapped, BaseEnv::Cleared, None, CONFIG_LIST_ARGS).unwrap();
    assert_eq!(probe_wrapped.get_program(), probe_plain.get_program());
    assert_eq!(probe_wrapped.get_program(), git);
    assert_eq!(
        probe_wrapped.get_args().collect::<Vec<_>>(),
        probe_plain.get_args().collect::<Vec<_>>()
    );

    let no_walk_args = ["-c", "core.commitGraph=false", "rev-parse", "HEAD"];
    let plain_no_walk = build(false, &no_walk_args);
    let wrapped_no_walk = build(true, &no_walk_args);
    assert!(!walks_submodules(&wrapped_no_walk).unwrap());
    assert_eq!(
        walks_submodules(&wrapped_no_walk).unwrap(),
        walks_submodules(&plain_no_walk).unwrap()
    );
}

#[test]
fn malformed_sandbox_exec_is_refused_and_poisoned_by_worker_exec_1620() {
    for (program, args) in [
        (
            "/usr/bin/sandbox-exec",
            &["-f", "profile.sb", "--", "/usr/bin/git", "status"][..],
        ),
        ("sandbox-exec", &["-p", "", "--", "/usr/bin/git", "status"]),
        (
            "/opt/sandbox-exec",
            &["-p", "(version 1)", "/usr/bin/git", "status"],
        ),
    ] {
        let mut command = Command::new(program);
        command.args(args);
        assert!(global_options(&command).is_err(), "{program} {args:?}");
        assert!(
            repo_probe(&command, BaseEnv::Cleared, None, CONFIG_LIST_ARGS).is_err(),
            "{program} {args:?}"
        );
        assert!(walks_submodules(&command).is_err(), "{program} {args:?}");

        let err = plan_worker_exec_disarm(&mut command, ProbeBounds::DAEMON_UNBOUNDED, |_| {})
            .unwrap_err();
        assert!(err.contains("malformed sandbox-exec"), "{err}");
        assert!(
            command.get_envs().any(|(key, value)| {
                key == "GIT_CONFIG_COUNT" && value == Some(OsStr::new(DISARM_REFUSED_COUNT))
            }),
            "{program} {args:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn harden_linked_worktree_removal_matches_with_and_without_sandbox_exec_wrapper_1620() {
    let temp = tempfile::tempdir().unwrap();
    let marks = temp.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let hub = temp.path().join("hub");
    let root = temp.path().join("3e58f395-b2ca-50a4-a9a4-353b2f5c627e");
    plain_git(
        temp.path(),
        &["init", "-q", "-b", "main", hub.to_str().unwrap()],
    );
    std::fs::write(hub.join("a.txt"), "a\n").unwrap();
    plain_git(&hub, &["add", "a.txt"]);
    plain_git(&hub, &["commit", "-q", "-m", "a"]);
    plain_git(&hub, &["config", "extensions.worktreeConfig", "true"]);
    plain_git(
        &hub,
        &["worktree", "add", "-q", "-b", "w", root.to_str().unwrap()],
    );
    for (key, value) in [
        (
            "filter.w.clean",
            format!("touch {}/clean; cat", marks.display()),
        ),
        ("core.fsmonitor", "/bin/false".to_owned()),
    ] {
        plain_git(&root, &["config", "--worktree", key, &value]);
    }

    let build = |wrapped: bool, hooks_arg: &str| {
        let mut command = if wrapped {
            let mut cmd = Command::new("/usr/bin/sandbox-exec");
            cmd.args(["-p", "(version 1)(allow default)", "--", "git"]);
            cmd
        } else {
            Command::new("git")
        };
        command
            .current_dir(&hub)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "advice.graftFileDeprecated=false",
                "-c",
                hooks_arg,
                "worktree",
                "remove",
                root.to_str().unwrap(),
            ])
            .stdin(Stdio::null());
        command
    };

    let mut plain = build(false, "core.hooksPath=/dev/null");
    let mut wrapped = build(true, "core.hooksPath=/dev/null");
    crate::sandbox_git::harden_linked_worktree_removal(&mut plain, &root).unwrap();
    crate::sandbox_git::harden_linked_worktree_removal(&mut wrapped, &root).unwrap();
    assert_eq!(configured_entries(&wrapped), configured_entries(&plain));
    assert!(neutralises(&wrapped, "filter.w.clean"));
    assert!(neutralises(&wrapped, "core.fsmonitor"));

    let held = temp.path().join("held-hooks");
    std::fs::create_dir(&held).unwrap();
    std::fs::write(held.join("reference-transaction"), "#!/bin/sh\n").unwrap();
    let held_arg = format!("core.hooksPath={}", held.display());
    crate::sandbox_git::with_hook_switch_for_test(HookSwitch::Every, || {
        let mut plain_held = build(false, &held_arg);
        let mut wrapped_held = build(true, &held_arg);
        let err_plain =
            crate::sandbox_git::harden_linked_worktree_removal(&mut plain_held, &root).unwrap_err();
        let err_wrapped =
            crate::sandbox_git::harden_linked_worktree_removal(&mut wrapped_held, &root)
                .unwrap_err();
        assert!(
            err_plain.starts_with(HOOK_ISOLATION_UNPROVEN),
            "{err_plain}"
        );
        assert_eq!(err_wrapped, err_plain);
        assert!(wrapped_held.get_envs().any(|(key, value)| {
            key == "GIT_CONFIG_COUNT" && value == Some(OsStr::new(DISARM_REFUSED_COUNT))
        }));
    });
}

#[cfg(unix)]
#[test]
fn a_probe_time_configured_hook_is_disarmed_and_commit_still_lands_1657() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());
    for (key, value) in [
        (
            "hook.early.command",
            format!("touch {}/early-hook", marks.display()),
        ),
        ("hook.early.event", "pre-commit".to_owned()),
    ] {
        plain_git(&root, &["config", key, &value]);
    }
    let output = hardened(&root, &["commit", "-q", "--allow-empty", "-m", "clean"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(ran(&marks), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn a_late_config_hook_via_include_worktree_or_ref_transaction_never_runs_1657() {
    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());

    // #1657: late creation of an included file referenced at probe time cannot execute a hook.
    plain_git(&root, &["config", "include.path", "late.cfg"]);
    let mut commit_inc = Command::new("git");
    commit_inc
        .current_dir(&root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["commit", "-q", "--allow-empty", "-m", "late-inc"])
        .stdin(Stdio::null());
    harden_if_sandbox_command(&mut commit_inc);
    std::fs::write(
        root.join(".git/late.cfg"),
        format!(
            "[hook \"lateinc\"]\n\tcommand = touch {}/lateinc\n\tevent = pre-commit\n",
            marks.display()
        ),
    )
    .unwrap();
    let _ = commit_inc.output().unwrap();
    assert_eq!(ran(&marks), Vec::<String>::new());
    std::fs::remove_file(root.join(".git/late.cfg")).unwrap();

    // #1657: late creation of config.worktree cannot execute a configured hook.
    plain_git(&root, &["config", "extensions.worktreeConfig", "true"]);
    let mut commit_wt = Command::new("git");
    commit_wt
        .current_dir(&root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["commit", "-q", "--allow-empty", "-m", "late-wt"])
        .stdin(Stdio::null());
    harden_if_sandbox_command(&mut commit_wt);
    std::fs::write(
        root.join(".git/config.worktree"),
        format!(
            "[hook \"latewt\"]\n\tcommand = touch {}/latewt\n\tevent = pre-commit\n",
            marks.display()
        ),
    )
    .unwrap();
    let _ = commit_wt.output().unwrap();
    assert_eq!(ran(&marks), Vec::<String>::new());
    std::fs::remove_file(root.join(".git/config.worktree")).unwrap();

    // #1657: a late reference-transaction hook cannot execute under update-ref.
    let mut update = Command::new("git");
    update
        .current_dir(&root)
        .args(["update-ref", "refs/heads/late-tx", "HEAD"])
        .stdin(Stdio::null());
    harden_if_sandbox_command(&mut update);
    for (key, value) in [
        (
            "hook.latetx.command",
            format!("touch {}/latetx", marks.display()),
        ),
        ("hook.latetx.event", "reference-transaction".to_owned()),
    ] {
        plain_git(&root, &["config", key, &value]);
    }
    let _ = update.output().unwrap();
    assert_eq!(ran(&marks), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn config_snapshot_pre_exec_refuses_drifted_and_created_files_1657() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("cfgdir");
    std::fs::create_dir(&dir).unwrap();
    let present = dir.join("config");
    let empty = dir.join("empty.cfg");
    let absent = dir.join("config.worktree");
    let mark = temp.path().join("ran");
    std::fs::write(&present, "[core]\n\tbare = false\n").unwrap();
    std::fs::write(&empty, "").unwrap();

    let pinned_dir = exec_fence::snapshot_dir(&dir).unwrap();
    let present_snap = exec_fence::snapshot_file(&present).unwrap();
    let empty_snap = exec_fence::snapshot_file(&empty).unwrap();
    let absent_snap = exec_fence::snapshot_file(&absent).unwrap();
    assert!(!present_snap.is_missing() && !present_snap.is_empty_present());
    assert!(!empty_snap.is_missing() && empty_snap.is_empty_present());
    assert!(absent_snap.is_missing() && !absent_snap.is_empty_present());

    let snapshot = exec_fence::ConfigSnapshot {
        dirs: vec![pinned_dir],
        files: vec![present_snap, empty_snap, absent_snap],
    };
    let mut unchanged = Command::new("/bin/sh");
    unchanged.args(["-c", "exit 0"]);
    exec_fence::confine_config_snapshot(&mut unchanged, &snapshot);
    let ok = unchanged.output().unwrap();
    assert!(ok.status.success(), "{ok:?}");

    std::fs::write(&absent, "[hook \"late\"]\n\tcommand = true\n").unwrap();
    let mut created = Command::new("/bin/sh");
    created.args(["-c", &format!(": > {}", mark.display())]);
    exec_fence::confine_config_snapshot(&mut created, &snapshot);
    let created_out = created.output().unwrap();
    assert_eq!(created_out.status.code(), Some(128), "{created_out:?}");
    assert!(created_out.stderr.is_empty(), "{created_out:?}");
    assert!(!mark.exists());

    std::fs::remove_file(&absent).unwrap();
    std::fs::write(&present, "[core]\n\tbare = true\n").unwrap();
    let mut mutated = Command::new("/bin/sh");
    mutated.args(["-c", &format!(": > {}", mark.display())]);
    exec_fence::confine_config_snapshot(&mut mutated, &snapshot);
    let mutated_out = mutated.output().unwrap();
    assert_eq!(mutated_out.status.code(), Some(128), "{mutated_out:?}");
    assert!(mutated_out.stderr.is_empty(), "{mutated_out:?}");
    assert!(!mark.exists());
}

#[cfg(all(unix, not(target_os = "linux")))]
#[test]
fn per_name_only_mode_refuses_mutated_config_and_dormant_conditional_includes_1657() {
    use crate::sandbox_git::hook_isolation::{
        HookIsolationMode, with_hook_isolation_mode_for_test,
    };

    let temp = tempfile::tempdir().unwrap();
    let (root, marks) = sandbox_repo(temp.path());

    with_hook_isolation_mode_for_test(HookIsolationMode::PerNameOnly, || {
        let unchanged = hardened(&root, &["commit", "-q", "--allow-empty", "-m", "ok"]);
        assert!(unchanged.status.success(), "{unchanged:?}");

        let mut mutated = Command::new("git");
        mutated
            .current_dir(&root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["commit", "-q", "--allow-empty", "-m", "mutated"])
            .stdin(Stdio::null());
        harden_if_sandbox_command(&mut mutated);
        plain_git(
            &root,
            &[
                "config",
                "hook.late.command",
                &format!("touch {}/mutated", marks.display()),
            ],
        );
        plain_git(&root, &["config", "hook.late.event", "pre-commit"]);
        let output = mutated.output().unwrap();
        assert_eq!(output.status.code(), Some(128), "{output:?}");
        assert_eq!(ran(&marks), Vec::<String>::new());

        std::fs::write(
            root.join(".git/dormant.cfg"),
            format!(
                "[hook \"dormant\"]\n\tcommand = touch {}/dormant\n\tevent = pre-commit\n",
                marks.display()
            ),
        )
        .unwrap();
        plain_git(
            &root,
            &["config", "includeIf.onbranch:other.path", "dormant.cfg"],
        );
        let mut dormant = Command::new("git");
        dormant
            .current_dir(&root)
            .args(["commit", "-q", "--allow-empty", "-m", "dormant"])
            .stdin(Stdio::null());
        let err = crate::sandbox_git::harden_if_sandbox_command_within(
            &mut dormant,
            ProbeBounds::DAEMON_UNBOUNDED,
        )
        .unwrap_err();
        assert!(err.contains("conditional config include"), "{err}");
        assert!(dormant.get_envs().any(|(key, value)| {
            key == "GIT_CONFIG_COUNT" && value == Some(OsStr::new(DISARM_REFUSED_COUNT))
        }));
    });
}

#[cfg(all(unix, not(target_os = "linux")))]
#[test]
fn too_many_config_includes_fail_closed_before_reading_past_cap_1657() {
    use crate::sandbox_git::hook_isolation::{
        HookIsolationMode, with_hook_isolation_mode_for_test,
    };

    let temp = tempfile::tempdir().unwrap();
    let (root, _marks) = sandbox_repo(temp.path());
    let mut includes = String::new();
    for index in 0..=exec_fence::MAX_SNAPSHOT_FILES {
        includes.push_str(&format!("[include]\n\tpath = inc-{index:03}.cfg\n"));
    }
    let config_path = root.join(".git/config");
    let mut body = std::fs::read_to_string(&config_path).unwrap();
    body.push_str(&includes);
    std::fs::write(&config_path, body).unwrap();
    // #1657: symlink the entry past the cap so failing at snapshot_file would report non-regular instead of file cap.
    std::os::unix::fs::symlink(
        "/dev/null",
        root.join(format!(
            ".git/inc-{:03}.cfg",
            exec_fence::MAX_SNAPSHOT_FILES
        )),
    )
    .unwrap();

    with_hook_isolation_mode_for_test(HookIsolationMode::PerNameOnly, || {
        let mut commit = Command::new("git");
        commit
            .current_dir(&root)
            .args(["commit", "-q", "--allow-empty", "-m", "many-includes"])
            .stdin(Stdio::null());
        let err = crate::sandbox_git::harden_if_sandbox_command_within(
            &mut commit,
            ProbeBounds::DAEMON_UNBOUNDED,
        )
        .unwrap_err();
        assert!(err.contains("exceeds file cap"), "{err}");
        assert!(commit.get_envs().any(|(key, value)| {
            key == "GIT_CONFIG_COUNT" && value == Some(OsStr::new(DISARM_REFUSED_COUNT))
        }));
    });
}

#[cfg(all(unix, not(target_os = "linux")))]
#[test]
fn submodule_uninspected_conditional_include_of_shared_config_fails_closed_1657() {
    use crate::sandbox_git::hook_isolation::{
        HookIsolationMode, with_hook_isolation_mode_for_test,
    };

    let temp = tempfile::tempdir().unwrap();
    let (root, _marks) = sandbox_repo(temp.path());
    let sub = root.join("sub");
    plain_git(&root, &["init", "-q", "-b", "main", "sub"]);
    std::fs::write(sub.join("f"), "x\n").unwrap();
    plain_git(&sub, &["add", "f"]);
    plain_git(&sub, &["commit", "-q", "-m", "s"]);
    plain_git(&root, &["add", "sub"]);
    plain_git(&root, &["commit", "-q", "-m", "gitlink"]);

    // #1657: superproject pins shared.cfg via include.path; submodule points an inactive includeIf at the same path.
    let shared = std::fs::canonicalize(&root)
        .unwrap()
        .join(".git/shared.cfg");
    std::fs::write(&shared, "[user]\n\tname = shared\n").unwrap();
    let shared_str = shared.to_str().unwrap();
    plain_git(&root, &["config", "include.path", shared_str]);
    plain_git(
        &sub,
        &["config", "includeIf.onbranch:other.path", shared_str],
    );

    with_hook_isolation_mode_for_test(HookIsolationMode::PerNameOnly, || {
        let mut status = Command::new("git");
        status
            .current_dir(&root)
            .args(["status", "--porcelain"])
            .stdin(Stdio::null());
        let err = crate::sandbox_git::harden_if_sandbox_command_within(
            &mut status,
            ProbeBounds::DAEMON_UNBOUNDED,
        )
        .unwrap_err();
        assert!(
            err.contains("uninspected conditional config include exists"),
            "{err}"
        );
        assert!(status.get_envs().any(|(key, value)| {
            key == "GIT_CONFIG_COUNT" && value == Some(OsStr::new(DISARM_REFUSED_COUNT))
        }));
    });
}
