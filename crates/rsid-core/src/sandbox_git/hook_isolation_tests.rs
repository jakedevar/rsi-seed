use super::*;

#[test]
fn a_git_release_is_read_through_vendor_suffixes_9488() {
    assert_eq!(parse_git_release("git version 2.98.0\n"), Some((2, 98, 0)));
    assert_eq!(
        parse_git_release("git version 2.39.3 (Apple Git-146)"),
        Some((2, 39, 3))
    );
    assert_eq!(
        parse_git_release("git version 2.45.1.windows.1"),
        Some((2, 45, 1))
    );
    assert_eq!(parse_git_release("git version 2.56"), Some((2, 56, 0)));
    assert_eq!(parse_git_release("hub version 2.14.2"), None);
    assert!(is_tested_release((2, 56, 1)));
    assert!(is_tested_release((2, 98, 4)));
    assert!(!is_tested_release((2, 55, 9)));
    assert!(!is_tested_release((2, 99, 0)));
}

#[cfg(unix)]
#[test]
fn the_running_gits_switch_is_the_one_its_release_documents_9488() {
    let report = host_git_report();
    let release = report.release.expect("git --version parses");
    // #1624: Git 2.54 (Apple Git 2.54.0) supports hook.<friendly-name>.enabled without event-wide hook.<event>.enabled=false, so the switch probe fails closed.
    if release >= (2, 54, 0) && release < (2, 56, 0) && report.switch.is_err() {
        assert!(!report.tested, "{report:?}");
        let err = report.switch.clone().unwrap_err();
        assert!(
            err.contains("hook.reference-transaction.enabled=false"),
            "{report:?}"
        );
        assert_eq!(hook_switch_of(&Command::new("git")), Err(err));
        let temp = tempfile::tempdir().unwrap();
        let hooks = temp.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        std::fs::write(hooks.join("reference-transaction"), "#!/bin/sh\n").unwrap();
        let mut command = Command::new("git");
        command
            .arg("-c")
            .arg(format!("core.hooksPath={}", hooks.display()));
        let refused = trusted_hooks_isolated(&command).unwrap_err();
        assert!(refused.starts_with(HOOK_ISOLATION_UNPROVEN), "{refused}");
        return;
    }
    let switch = report
        .switch
        .clone()
        .expect("the hook switch probe proves a semantics");
    if release <= (2, 56, u32::MAX) {
        assert_eq!(switch, HookSwitch::ConfiguredOnly, "{report:?}");
    }
    if release >= (2, 98, 0) {
        assert_eq!(switch, HookSwitch::Every, "{report:?}");
    }
    assert_eq!(hook_switch_of(&Command::new("git")), Ok(switch));
}

#[cfg(unix)]
#[test]
fn every_hook_event_the_running_git_names_is_switched_off_9488() {
    let temp = tempfile::tempdir().unwrap();
    let path = std::env::var_os("PATH");
    let git = resolve_program(OsStr::new("git"), path.as_deref()).expect("git on PATH");
    let init = Command::new(&git)
        .args(["init", "-q"])
        .arg(temp.path())
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    let binary = std::fs::read(&git).unwrap();
    let mut candidates: Vec<&str> = binary
        .split(|byte| !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-'))
        .filter_map(|run| std::str::from_utf8(run).ok())
        .filter(|name| {
            name.len() >= 6 && name.contains('-') && name.split('-').all(|part| !part.is_empty())
        })
        .collect();
    candidates.sort_unstable();
    candidates.dedup();
    let known: Vec<&str> = candidates
        .into_iter()
        .filter(|name| {
            let listed = Command::new(&git)
                .current_dir(temp.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("LC_ALL", "C")
                .args(["hook", "list", name])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&listed.stderr);
            stderr.contains("no hooks found for event")
        })
        .collect();
    assert!(
        known.contains(&"reference-transaction") || known.is_empty(),
        "the scan finds a known event when git can list hooks: {known:?}"
    );
    let unswitched: Vec<&&str> = known
        .iter()
        .filter(|name| !crate::sandbox_git::HOOK_EVENTS.contains(name))
        .collect();
    assert!(
        unswitched.is_empty(),
        "add these git hook events to HOOK_EVENTS: {unswitched:?}"
    );
}

#[test]
fn the_hooks_path_a_command_names_is_its_last_global_one_9488() {
    let named = |args: &[&str], env: &[(&str, &str)]| {
        let mut command = Command::new("git");
        command.args(args);
        for (key, value) in env {
            command.env(key, value);
        }
        command_line_hooks(&command).unwrap()
    };
    let directory = |path: &str| Some(NamedHooks::Directory(PathBuf::from(path)));
    assert_eq!(named(&["status"], &[]), None);
    assert_eq!(
        named(&["-c", "core.hooksPath=/a", "-C", "/r", "update-ref"], &[]),
        directory("/a")
    );
    assert_eq!(
        named(
            &[
                "-c",
                "core.hooksPath=/a",
                "-c",
                "Core.HooksPath=/dev/null",
                "status"
            ],
            &[]
        ),
        directory("/dev/null")
    );
    assert_eq!(
        named(&["-C", "-c", "status", "-c", "core.hooksPath=/late"], &[]),
        None
    );
    assert_eq!(
        named(
            &["--config-env=core.hooksPath=SEED_TEST_HOOKS_9488", "status"],
            &[("SEED_TEST_HOOKS_9488", "/b")]
        ),
        directory("/b")
    );
    assert_eq!(
        named(
            &[
                "--config-env",
                "core.hooksPath=SEED_TEST_UNSET_9488",
                "status"
            ],
            &[]
        ),
        Some(NamedHooks::Unresolved)
    );
    assert_eq!(
        named(
            &["status"],
            &[("GIT_CONFIG_PARAMETERS", "'core.hooksPath'='/c'")]
        ),
        Some(NamedHooks::Unresolved)
    );
}

#[cfg(unix)]
#[test]
fn only_a_hooks_directory_holding_a_hook_needs_the_switch_proved_9488() {
    let temp = tempfile::tempdir().unwrap();
    let empty = temp.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let held = temp.path().join("held");
    std::fs::create_dir(&held).unwrap();
    std::fs::write(held.join("reference-transaction"), "#!/bin/sh\n").unwrap();
    let directory = |path: &Path| NamedHooks::Directory(path.to_path_buf());
    assert!(holds_no_hook(&directory(Path::new("/dev/null"))));
    assert!(holds_no_hook(&directory(&empty)));
    assert!(holds_no_hook(&directory(
        &temp.path().join("never-created")
    )));
    assert!(!holds_no_hook(&directory(&held)));
    assert!(!holds_no_hook(&directory(Path::new("relative/hooks"))));
    assert!(!holds_no_hook(&NamedHooks::Unresolved));

    let named = |dir: &Path| {
        let mut command = Command::new("git");
        command
            .arg("-c")
            .arg(format!("core.hooksPath={}", dir.display()));
        command
    };
    with_hook_switch_for_test(HookSwitch::Every, || {
        assert_eq!(trusted_hooks_isolated(&named(&empty)), Ok(()));
        let refused = trusted_hooks_isolated(&named(&held)).unwrap_err();
        assert!(refused.starts_with(HOOK_ISOLATION_UNPROVEN), "{refused}");
    });
    with_hook_switch_for_test(HookSwitch::ConfiguredOnly, || {
        assert_eq!(trusted_hooks_isolated(&named(&held)), Ok(()));
    });
}

#[cfg(unix)]
#[test]
fn a_section_sees_the_config_parameters_git_gives_its_hook_9488() {
    use std::os::unix::fs::PermissionsExt as _;
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let hooks = temp.path().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    let seen = temp.path().join("seen");
    let hook = hooks.join("reference-transaction");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\n[ \"$1\" = prepared ] || exit 0\nprintf '%s' \"$GIT_CONFIG_PARAMETERS\" > {}\n",
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    let plain = |args: &[&str]| {
        let output = Command::new("git")
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    plain(&["init", "-q", repo.to_str().unwrap()]);
    plain(&[
        "-C",
        repo.to_str().unwrap(),
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "a",
    ]);
    let mut command = Command::new("git");
    command
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.display()))
        .args(["-C", repo.to_str().unwrap()])
        .args([
            "-c",
            "core.commitGraph=false",
            "-c",
            "rsi.quoted=it's !here",
            "-c",
            "rsi.bare",
        ])
        .args(["update-ref", "refs/heads/kept", "HEAD"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env_remove("GIT_CONFIG_PARAMETERS");
    let expected = hook_environment(&command).unwrap();
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let seen = std::fs::read_to_string(&seen).unwrap();
    let parameters = expected
        .iter()
        .find(|(key, _)| key == "GIT_CONFIG_PARAMETERS")
        .and_then(|(_, value)| value.clone())
        .unwrap();
    assert_eq!(parameters, OsString::from(seen));
    assert!(expected.contains(&(
        OsString::from("GIT_NO_REPLACE_OBJECTS"),
        Some(OsString::from("1"))
    )));
}

#[test]
fn command_line_hooks_and_hook_environment_match_with_and_without_sandbox_exec_wrapper_1620() {
    let git = "/Library/Developer/CommandLineTools/usr/bin/git";
    let build = |wrapped: bool, args: &[&str], env: &[(&str, &str)]| {
        let mut command = if wrapped {
            let mut cmd = Command::new("/usr/bin/sandbox-exec");
            cmd.args(["-p", "(version 1)(allow default)", "--", git]);
            cmd
        } else {
            Command::new(git)
        };
        command.args(args);
        for (key, value) in env {
            command.env(key, value);
        }
        command
    };

    let cases: &[(&[&str], &[(&str, &str)], Option<NamedHooks>)] = &[
        (&["status"], &[], None),
        (
            &["-c", "core.hooksPath=/a", "-C", "/r", "update-ref"],
            &[],
            Some(NamedHooks::Directory(PathBuf::from("/a"))),
        ),
        (
            &[
                "-c",
                "core.hooksPath=/a",
                "-c",
                "Core.HooksPath=/dev/null",
                "status",
            ],
            &[],
            Some(NamedHooks::Directory(PathBuf::from("/dev/null"))),
        ),
        (
            &["-C", "-c", "status", "-c", "core.hooksPath=/late"],
            &[],
            None,
        ),
        (
            &["--config-env=core.hooksPath=SEED_TEST_HOOKS_1620", "status"],
            &[("SEED_TEST_HOOKS_1620", "/b")],
            Some(NamedHooks::Directory(PathBuf::from("/b"))),
        ),
        (
            &[
                "--config-env",
                "core.hooksPath=SEED_TEST_UNSET_1620",
                "status",
            ],
            &[],
            Some(NamedHooks::Unresolved),
        ),
    ];
    for (args, env, expected) in cases {
        let plain = build(false, args, env);
        let wrapped = build(true, args, env);
        assert_eq!(command_line_hooks(&plain).unwrap(), *expected, "{args:?}");
        assert_eq!(
            command_line_hooks(&wrapped).unwrap(),
            command_line_hooks(&plain).unwrap(),
            "{args:?}"
        );
    }

    let hook_args = [
        "-c",
        "core.hooksPath=/trusted/hooks",
        "-C",
        "/repo",
        "-c",
        "core.commitGraph=false",
        "-c",
        "rsi.quoted=it's !here",
        "-c",
        "rsi.bare",
        "update-ref",
        "refs/heads/kept",
        "HEAD",
    ];
    let mut plain = build(false, &hook_args, &[("GIT_NO_REPLACE_OBJECTS", "1")]);
    plain.env_remove("GIT_CONFIG_PARAMETERS");
    let mut wrapped = build(true, &hook_args, &[("GIT_NO_REPLACE_OBJECTS", "1")]);
    wrapped.env_remove("GIT_CONFIG_PARAMETERS");
    let plain_env = hook_environment(&plain).unwrap();
    let wrapped_env = hook_environment(&wrapped).unwrap();
    assert_eq!(wrapped_env, plain_env);
    let params = wrapped_env
        .iter()
        .find(|(key, _)| key == "GIT_CONFIG_PARAMETERS")
        .and_then(|(_, value)| value.as_deref())
        .and_then(OsStr::to_str)
        .unwrap();
    assert!(
        params.contains("'core.hooksPath'='/trusted/hooks'"),
        "{params}"
    );
    assert!(params.contains("'core.commitGraph'='false'"), "{params}");
    assert!(params.contains("'rsi.bare'="), "{params}");
}

#[cfg(unix)]
#[test]
fn hook_switch_of_resolves_the_unwrapped_git_1620() {
    let mut missing = Command::new("/usr/bin/sandbox-exec");
    missing.args([
        "-p",
        "(version 1)(allow default)",
        "--",
        "/nonexistent-git-1620",
        "update-ref",
    ]);
    let err = hook_switch_of(&missing).unwrap_err();
    assert!(err.contains("/nonexistent-git-1620"), "{err}");
    assert!(!err.contains("sandbox-exec"), "{err}");

    let plain = Command::new("git");
    let mut wrapped = Command::new("/usr/bin/sandbox-exec");
    wrapped.args([
        "-p",
        "(version 1)(allow default)",
        "--",
        "git",
        "update-ref",
    ]);
    assert_eq!(hook_switch_of(&wrapped), hook_switch_of(&plain));
}

#[test]
fn malformed_sandbox_exec_is_rejected_by_hook_isolation_1620() {
    for (program, args) in [
        (
            "/usr/bin/sandbox-exec",
            &["-f", "profile.sb", "--", "/usr/bin/git", "status"][..],
        ),
        (
            "sandbox-exec",
            &[
                "-p",
                "(version 1)",
                "/usr/bin/git",
                "-c",
                "core.hooksPath=/a",
            ],
        ),
        ("/opt/bin/sandbox-exec", &["-p", "", "--", "/usr/bin/git"]),
    ] {
        let mut command = Command::new(program);
        command.args(args);
        assert!(command_line_hooks(&command).is_err(), "{program} {args:?}");
        assert!(hook_environment(&command).is_err(), "{program} {args:?}");
        assert!(
            trusted_hooks_isolated(&command).is_err(),
            "{program} {args:?}"
        );
        with_hook_switch_for_test(HookSwitch::ConfiguredOnly, || {
            assert!(hook_switch_of(&command).is_err(), "{program} {args:?}");
        });
    }
}

#[cfg(unix)]
#[test]
fn per_name_hook_isolation_mode_is_proved_and_unprovable_git_fails_closed_1657() {
    use std::os::unix::fs::PermissionsExt as _;

    let report = host_git_report();
    let release = report.release.expect("git --version parses");
    warm_host_git_hook_isolation_mode();
    let mode = hook_isolation_mode_within(&Command::new("git"), None)
        .expect("host git hook isolation mode probes cleanly");
    if release >= (2, 54, 0) && release < (2, 56, 0) && report.switch.is_err() {
        assert_eq!(mode, HookIsolationMode::PerNameOnly, "{report:?}");
    } else if let Ok(switch) = report.switch {
        assert_eq!(mode, HookIsolationMode::EventSwitch(switch), "{report:?}");
    }

    let temp = tempfile::tempdir().unwrap();
    let broken_git = temp.path().join("broken-git");
    std::fs::write(
        &broken_git,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n\
             init) mkdir -p \"$4\" ;;\n\
             config) ;;\n\
             hash-object) printf '0000000000000000000000000000000000000000\\n' ;;\n\
             -c) : > {DIRECTORY_MARK}; : > {CONFIGURED_MARK} ;;\n\
             esac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&broken_git, std::fs::Permissions::from_mode(0o755)).unwrap();
    let broken_cmd = Command::new(&broken_git);
    let err = hook_isolation_mode_within(&broken_cmd, None).unwrap_err();
    assert!(
        err.contains("per-name disable"),
        "expected unprovable git to fail closed: {err}"
    );

    let hung_git = temp.path().join("hung-git");
    std::fs::write(&hung_git, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&hung_git, std::fs::Permissions::from_mode(0o755)).unwrap();
    let started = Instant::now();
    let err = hook_isolation_mode_within(
        &Command::new(&hung_git),
        Some(started + Duration::from_millis(200)),
    )
    .unwrap_err();
    assert!(
        err.contains("timed out") || err.contains("no time left"),
        "expected bounded probe timeout: {err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "probe outran caller deadline: {:?}",
        started.elapsed()
    );
}
