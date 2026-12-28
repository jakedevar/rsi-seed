// #1613: the platform-neutral fence on macOS: built through Seatbelt, each Landlock-only entry point a typed refusal, never a silent no-op.

use super::*;
use crate::sbpl::Protected;
use crate::seatbelt::{SeatbeltFence, already_confined, emit_seatbelt_skip};
use nix::libc;
use rsi_common::worker_fs_isolation::{FsAccess, FsGrant};
use std::path::Path;
use std::process::{Command, Stdio};

struct Layout {
    _dir: tempfile::TempDir,
    root: PathBuf,
    rw: PathBuf,
    ro: PathBuf,
    outside: PathBuf,
}

fn layout() -> Layout {
    let dir = tempfile::Builder::new()
        .prefix("rsi-1613")
        .tempdir_in("/tmp")
        .unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (rw, ro, outside) = (root.join("rw"), root.join("ro"), root.join("o"));
    for path in [&rw, &ro, &outside] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(outside.join("secret"), "RSI-1613-NOT-A-CREDENTIAL\n").unwrap();
    Layout {
        _dir: dir,
        root,
        rw,
        ro,
        outside,
    }
}

fn policy(layout: &Layout) -> SessionFsPolicy {
    SessionFsPolicy {
        grants: vec![FsGrant {
            path: layout.rw.clone(),
            access: FsAccess::Rw,
            source: "sandbox".into(),
        }],
        ..SessionFsPolicy::default()
    }
}

fn routed(layout: &Layout) -> LandlockFence {
    LandlockFence::seatbelt(
        SeatbeltFence::from_policy(&policy(layout), &Protected::default()).unwrap(),
    )
}

fn cat(fence: &LandlockFence, path: &Path) -> Command {
    let mut command = fence.command("/bin/cat");
    command.arg(path).env_clear().stdin(Stdio::null());
    command
}

#[test]
fn availability_is_the_seatbelt_question_1613() {
    assert_eq!(available(), crate::seatbelt::available());
    assert_eq!(available(), !already_confined());
}

#[test]
fn a_fence_is_built_only_outside_a_seatbelt_profile_1613() {
    let layout = layout();
    let rules = explicit_rules(&layout);
    match (
        LandlockFence::from_policy(&policy(&layout)),
        LandlockFence::from_rules(&rules),
    ) {
        (Err(FenceError::Unsupported(policy)), Err(FenceError::Unsupported(rules))) => {
            assert!(already_confined());
            for why in [policy, rules] {
                assert!(
                    why.contains("already runs under a Seatbelt profile"),
                    "{why}"
                );
                assert!(why.starts_with(rsi_common::worker_fs_isolation::REASON_UNSUPPORTED));
            }
            // #1654: print a visible skip marker when already confined instead of silently passing.
            emit_seatbelt_skip(
                "a_fence_is_built_only_outside_a_seatbelt_profile_1613",
                "already confined",
            );
        }
        (Ok(fence), Ok(_)) => {
            assert!(!already_confined());
            assert!(fence.missing().is_empty());
            let mut denied = cat(&fence, &layout.outside.join("secret"));
            let output = denied.output().unwrap();
            assert!(!output.status.success(), "{output:?}");
            assert!(output.stdout.is_empty());
        }
        _ => panic!("the policy and the rules disagree on availability"),
    }
}

#[test]
fn the_routed_fence_confines_its_spawn_or_fails_it_closed_1613() {
    let layout = layout();
    let fence = routed(&layout);
    let mut denied = cat(&fence, &layout.outside.join("secret"));
    let result = denied.output();
    if already_confined() {
        assert_eq!(
            result.err().and_then(|e| e.raw_os_error()),
            Some(libc::EPERM)
        );
        emit_seatbelt_skip(
            "the_routed_fence_confines_its_spawn_or_fails_it_closed_1613",
            "already confined",
        );
        return;
    }
    let output = result.unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn routed_tokio_command_keeps_late_arguments_and_environment_1616() {
    let layout = layout();
    let fence = routed(&layout);
    let result = fence
        .tokio_command("/bin/sh")
        .env_clear()
        .env("SEATBELT_CHILD_ENV_CHECK", "expected_1614")
        .current_dir(&layout.rw)
        .args(["-c", r#"printf '%s' "$SEATBELT_CHILD_ENV_CHECK""#])
        .output()
        .await;
    if already_confined() {
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPERM));
        emit_seatbelt_skip(
            "routed_tokio_command_keeps_late_arguments_and_environment_1616",
            "already confined",
        );
        return;
    }
    let output = result.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"expected_1614");
}

#[test]
fn landlock_only_entry_points_are_typed_refusals_1613() {
    let layout = layout();
    let mut fence = routed(&layout);
    let ran = std::sync::atomic::AtomicBool::new(false);
    let refused = fence
        .run_confined(|| ran.store(true, std::sync::atomic::Ordering::SeqCst))
        .err()
        .map(|error| error.kind());
    assert_eq!(refused, Some(std::io::ErrorKind::Unsupported));
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        fence
            .run_on_confined_thread(|| ())
            .err()
            .map(|error| error.kind()),
        Some(std::io::ErrorKind::Unsupported)
    );
    assert!(matches!(
        fence.confine_scoped(&Command::new("/usr/bin/true"), Path::new("/usr/bin/true")),
        Err(FenceError::Unsupported(_))
    ));
    assert!(matches!(
        fence.isolate_devpts(),
        Err(FenceError::Unsupported(_))
    ));
}

#[test]
fn a_command_handed_to_the_exec_helper_cannot_start_1613() {
    let layout = layout();
    let fence = routed(&layout);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // #1654: construct and spawn the tokio Command inside block_on so a Tokio reactor is always active.
    let error = runtime
        .block_on(async {
            let mut helper = tokio::process::Command::new("/usr/bin/true");
            helper.env_clear().stdin(Stdio::null());
            fence.hand_to_exec_helper(&mut helper);
            helper.output().await
        })
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOTSUP), "{error}");
}

fn rule(path: &Path, read: bool, execute: bool, write: WriteRights, system: bool) -> PathRule {
    PathRule {
        path: path.to_path_buf(),
        read,
        execute,
        write,
        system,
    }
}

fn explicit_rules(layout: &Layout) -> Vec<PathRule> {
    vec![
        rule(Path::new("/usr"), true, false, WriteRights::None, true),
        rule(
            Path::new("/usr/bin/true"),
            true,
            true,
            WriteRights::None,
            true,
        ),
        rule(Path::new("/dev/null"), true, false, WriteRights::All, true),
        rule(&layout.ro, true, false, WriteRights::None, false),
        rule(&layout.rw, true, false, WriteRights::All, false),
        rule(&layout.outside, true, false, WriteRights::PlainFiles, false),
    ]
}

fn spawn(
    fence: &SeatbeltFence,
    program: &str,
    layout: &Layout,
) -> std::io::Result<std::process::Output> {
    let mut command = fence.command(program);
    command
        .env_clear()
        .current_dir(&layout.rw)
        .stdin(Stdio::null());
    command.output()
}

#[test]
fn an_explicit_ruleset_maps_read_write_and_execute_onto_one_profile_1613() {
    let layout = layout();
    let fence = seatbelt_route::from_rules(&explicit_rules(&layout)).unwrap();
    let profile = fence.profile().to_str().unwrap().to_owned();
    let quoted = |path: &Path| format!("\"{}\"", path.display());
    assert!(profile.contains(&format!(
        "(allow file-read* file-map-executable (subpath {}))",
        quoted(&layout.ro)
    )));
    for written in [&layout.rw, &layout.outside] {
        assert!(profile.contains(&format!(
            "(allow file-read* file-map-executable file-write* file-ioctl file-clone file-link (subpath {}))",
            quoted(written)
        )));
    }
    assert!(
        profile
            .contains("(deny process-exec*)\n(allow process-exec* (literal \"/usr/bin/true\"))\n")
    );
    for required in [
        "(deny process-fork)\n",
        "(deny network-outbound (remote ip))\n",
        "(deny network-inbound (local ip))\n",
        "(deny network-outbound (remote unix-socket))\n",
        "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n",
    ] {
        assert!(
            profile.contains(required),
            "missing {required} in:\n{profile}"
        );
    }
    assert!(!profile.contains("unix-socket (subpath"), "{profile}");
    let shell = spawn(&fence, "/bin/sh", &layout);
    let tool = spawn(&fence, "/usr/bin/true", &layout);
    if already_confined() {
        for result in [shell, tool] {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPERM));
        }
        emit_seatbelt_skip(
            "an_explicit_ruleset_maps_read_write_and_execute_onto_one_profile_1613",
            "already confined",
        );
        return;
    }
    let denied = shell.unwrap();
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("Operation not permitted"),
        "{denied:?}"
    );
    assert!(tool.unwrap().status.success());
}

#[test]
fn an_explicit_rule_that_resolves_elsewhere_refuses_the_fence_1613() {
    let layout = layout();
    let link = layout.root.join("rule-link");
    std::os::unix::fs::symlink(&layout.outside, &link).unwrap();
    let mut rules = explicit_rules(&layout);
    rules.push(rule(&link, true, false, WriteRights::None, false));
    assert!(matches!(
        seatbelt_route::from_rules(&rules),
        Err(FenceError::Construction(_))
    ));
    let mut rules = explicit_rules(&layout);
    rules.push(rule(
        Path::new("/etc"),
        true,
        false,
        WriteRights::None,
        true,
    ));
    let fence = seatbelt_route::from_rules(&rules).unwrap();
    assert!(
        fence
            .profile()
            .to_str()
            .unwrap()
            .contains("(allow file-read* file-map-executable (subpath \"/private/etc\"))")
    );
}

#[test]
fn an_explicit_ruleset_that_executes_nothing_is_refused_1613() {
    let layout = layout();
    let nothing = [rule(&layout.rw, true, false, WriteRights::All, false)];
    let absent = [
        rule(&layout.rw, true, false, WriteRights::All, false),
        rule(
            &layout.root.join("absent-git"),
            true,
            true,
            WriteRights::None,
            true,
        ),
    ];
    for rules in [&nothing[..], &absent[..]] {
        assert!(matches!(
            seatbelt_route::from_rules(rules),
            Err(FenceError::Construction(_))
        ));
    }
}

// #1613: the test process itself forks, so its own profile, if any, cannot deny fork.
#[test]
fn the_git_process_check_fails_where_fork_is_allowed_1613() {
    assert!(!seatbelt_route::forks_denied());
    assert_eq!(
        restrict_git_process()
            .err()
            .and_then(|error| error.raw_os_error()),
        Some(libc::ENOTRECOVERABLE)
    );
}

#[test]
fn a_check_before_sandbox_exec_fails_the_spawn_closed_1616() {
    let layout = layout();
    let fence = seatbelt_route::from_rules(&explicit_rules(&layout)).unwrap();
    let mut command =
        LandlockFence::seatbelt(fence).command_then("/usr/bin/true", restrict_git_process);
    command.env_clear().stdin(Stdio::null());
    let error = command.output().err().expect("no profile here denies fork");
    let expected = if already_confined() {
        emit_seatbelt_skip(
            "a_check_before_sandbox_exec_fails_the_spawn_closed_1616",
            "already confined",
        );
        libc::EPERM
    } else {
        libc::ENOTRECOVERABLE
    };
    assert_eq!(error.raw_os_error(), Some(expected), "{error}");
}

#[test]
fn the_reserved_stores_admit_only_the_bound_store_read_only_1613() {
    let layout = layout();
    let base = layout.root.join("object-stores");
    let objects = base.join("a".repeat(64)).join("repo/objects");
    let other = base.join("b".repeat(64)).join("repo/objects");
    std::fs::create_dir_all(&objects).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let mut grants = policy(&layout).grants;
    let mut protected = Protected::default();
    seatbelt_route::store_rules(&base, Some(objects.as_path()), &mut grants, &mut protected)
        .unwrap();
    assert_eq!(
        grants.last(),
        Some(&FsGrant {
            path: objects.clone(),
            access: FsAccess::Ro,
            source: "seed_object_store".into(),
        })
    );
    assert_eq!(
        protected.deny,
        vec![rsi_common::worker_fs_isolation::NeverGrantRule::Subtree {
            path: base.clone(),
            except: vec![objects.clone()],
        }]
    );
    let fence = SeatbeltFence::from_policy(
        &SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        },
        &protected,
    )
    .unwrap();
    let profile = fence.profile().to_str().unwrap().to_owned();
    let readable = profile
        .find(&format!(
            "(allow file-read* file-map-executable (subpath \"{}\"))",
            objects.display()
        ))
        .unwrap();
    let no_exec = profile
        .find(&format!(
            "(deny process-exec* (subpath \"{}\"))\n",
            objects.display()
        ))
        .unwrap();
    let read_only = profile
        .find(&format!(
            "(deny file-write* file-ioctl file-clone file-link (subpath \"{}\"))",
            objects.display()
        ))
        .unwrap();
    let hash_dir = objects.parent().unwrap().parent().unwrap();
    let repo_dir = objects.parent().unwrap();
    for ancestor in [&base, hash_dir, repo_dir] {
        assert!(
            profile.contains(&format!(
                "(deny file-read-data file-read-xattr file-map-executable file-write* file-ioctl file-clone file-link (literal \"{}\"))\n",
                ancestor.display()
            )),
            "missing ancestor data/write deny for {}:\n{profile}",
            ancestor.display()
        );
    }
    let denied = profile
        .find(&format!(
            "(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (require-all (subpath \"{}\") (require-not (subpath \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\"))))",
            base.display(),
            objects.display(),
            base.display(),
            hash_dir.display(),
            repo_dir.display(),
        ))
        .unwrap();
    assert!(
        readable < no_exec && no_exec < read_only && read_only < denied,
        "{profile}"
    );
    assert!(!profile.contains(&other.display().to_string()), "{profile}");
    let mut overlapping = vec![FsGrant {
        path: layout.root.clone(),
        access: FsAccess::Rw,
        source: "extra".into(),
    }];
    assert!(matches!(
        seatbelt_route::store_rules(&base, None, &mut overlapping, &mut Protected::default()),
        Err(FenceError::Construction(_))
    ));
    let missing = base.join("c".repeat(64)).join("repo/objects");
    assert!(matches!(
        seatbelt_route::store_rules(
            &base,
            Some(missing.as_path()),
            &mut Vec::new(),
            &mut Protected::default()
        ),
        Err(FenceError::Construction(_))
    ));
}

// #1646: verify canonicalized outer seed-home and object-stores Subtree denies keep the bound store read-only, ancestors metadata-only, and siblings denied.
#[test]
fn bound_object_store_survives_outer_seed_home_deny_and_canonicalizes_paths_1646() {
    let layout = layout();
    let seed_home = layout.root.join("seed-home");
    let base = seed_home.join("object-stores");
    let hash_dir = base.join("a".repeat(64));
    let repo_dir = hash_dir.join("repo");
    let objects = repo_dir.join("objects");
    let sibling = base.join("b".repeat(64)).join("repo/objects");
    std::fs::create_dir_all(&objects).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();

    // #1646: spell the outer seed-home and store base through the root /tmp symlink to prove canonical comparison and emission.
    let uncanonical_root = Path::new("/tmp").join(layout.root.file_name().unwrap());
    let uncanonical_seed_home = uncanonical_root.join("seed-home");
    let uncanonical_base = uncanonical_seed_home.join("object-stores");

    let mut grants = policy(&layout).grants;
    let mut protected = Protected {
        deny: vec![
            rsi_common::worker_fs_isolation::NeverGrantRule::Subtree {
                path: uncanonical_seed_home.clone(),
                except: Vec::new(),
            },
            rsi_common::worker_fs_isolation::NeverGrantRule::Subtree {
                path: uncanonical_base.clone(),
                except: Vec::new(),
            },
        ],
        read_only: Vec::new(),
    };
    seatbelt_route::store_rules(
        &uncanonical_base,
        Some(objects.as_path()),
        &mut grants,
        &mut protected,
    )
    .unwrap();
    let fence = SeatbeltFence::from_policy(
        &SessionFsPolicy {
            grants,
            ..SessionFsPolicy::default()
        },
        &protected,
    )
    .unwrap();
    let profile = fence.profile().to_str().unwrap();

    assert!(
        !profile.contains(&format!("\"{}", uncanonical_root.display())),
        "uncanonical /tmp path leaked into profile:\n{profile}"
    );
    let allow_store = format!(
        "(allow file-read* file-map-executable (subpath \"{}\"))\n",
        objects.display()
    );
    assert!(profile.contains(&allow_store), "{profile}");
    let outer_deny = format!(
        "(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (require-all (subpath \"{}\") (require-not (subpath \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\"))))\n",
        seed_home.display(),
        objects.display(),
        seed_home.display(),
        base.display(),
        hash_dir.display(),
        repo_dir.display()
    );
    assert!(
        profile.contains(&outer_deny),
        "outer seed-home deny must subtract bound store and metadata-only ancestors:\n{profile}"
    );
    let base_deny = format!(
        "(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (require-all (subpath \"{}\") (require-not (subpath \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\"))))\n",
        base.display(),
        objects.display(),
        base.display(),
        hash_dir.display(),
        repo_dir.display()
    );
    assert!(
        profile.contains(&base_deny),
        "object-stores deny must subtract bound store and metadata-only ancestors:\n{profile}"
    );
    for ancestor in [&seed_home, &base, &hash_dir, &repo_dir] {
        assert!(
            profile.contains(&format!(
                "(deny file-read-data file-read-xattr file-map-executable file-write* file-ioctl file-clone file-link (literal \"{}\"))\n",
                ancestor.display()
            )),
            "ancestor {} must deny data/readdir and write:\n{profile}",
            ancestor.display()
        );
    }
    assert!(
        profile.contains(&format!(
            "(deny file-write* file-ioctl file-clone file-link (subpath \"{}\"))\n",
            objects.display()
        )),
        "bound store must deny writes:\n{profile}"
    );
    assert!(
        profile.contains(&format!(
            "(deny process-exec* (subpath \"{}\"))\n",
            objects.display()
        )),
        "bound store must deny exec:\n{profile}"
    );
    assert!(
        !profile.contains(&sibling.display().to_string()),
        "sibling store must stay denied:\n{profile}"
    );

    let compile = Command::new("/usr/bin/sandbox-exec")
        .args(["-p", profile, "--", "/bin/echo", "compiled"])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if already_confined() {
        assert!(!compile.status.success(), "{compile:?}");
        assert!(
            String::from_utf8_lossy(&compile.stderr)
                .contains("sandbox_apply: Operation not permitted"),
            "Seatbelt profile failed to compile:\n{compile:?}\n{profile}"
        );
    } else {
        assert!(compile.status.success(), "{compile:?}");
        assert_eq!(compile.stdout, b"compiled\n");
    }
}

#[test]
fn from_rules_refuses_profiles_missing_hardened_denies_1618() {
    let layout = layout();
    let fence = seatbelt_route::from_rules(&explicit_rules(&layout)).unwrap();
    let profile = fence.profile().to_str().unwrap();
    assert!(seatbelt_route::verify_hardened_git_profile(profile).is_ok());
    for required in [
        "(allow process-exec* (literal \"/usr/bin/true\"))\n",
        "(deny process-fork)\n",
        "(deny network-outbound (remote ip))\n",
        "(deny network-inbound (local ip))\n",
    ] {
        let stripped = profile.replacen(required, "", 1);
        assert_ne!(stripped, profile, "expected {required} in profile");
        assert!(
            matches!(
                seatbelt_route::verify_hardened_git_profile(&stripped),
                Err(FenceError::Construction(_))
            ),
            "removing {required} must be refused"
        );
    }
}

#[test]
fn a_goal_check_profile_differs_from_daemon_git_only_by_the_fork_deny_9791() {
    let layout = layout();
    let rules = explicit_rules(&layout);
    let git = seatbelt_route::from_rules(&rules).unwrap();
    let check = seatbelt_route::from_rules_forking(&rules).unwrap();
    let git = git.profile().to_str().unwrap();
    let check = check.profile().to_str().unwrap();
    assert_eq!(git.matches("(deny process-fork)\n").count(), 1);
    assert_eq!(check, git.replace("(deny process-fork)\n", ""));
    assert!(seatbelt_route::verify_hardened_git_profile(check).is_err());
}

#[test]
fn the_check_sweep_ends_its_own_sandbox_and_no_other_9791() {
    if already_confined() {
        emit_seatbelt_skip(
            "the_check_sweep_ends_its_own_sandbox_and_no_other_9791",
            "already confined",
        );
        return;
    }
    let layout = layout();
    let fence = |dir: &Path| {
        let rule = |path: &str, execute, system| PathRule {
            path: path.into(),
            read: true,
            execute,
            write: WriteRights::None,
            system,
        };
        seatbelt_route::from_rules_forking(&[
            rule("/bin/sleep", true, true),
            rule(dir.to_str().unwrap(), false, false),
        ])
        .unwrap()
    };
    let start = |mut command: Command| command.arg("60").spawn().unwrap();
    let mut own = start(fence(&layout.ro).command("/bin/sleep"));
    let mut others = [
        start(fence(&layout.rw).command("/bin/sleep")),
        start(Command::new("/bin/sleep")),
        // A foreign sandbox that reads everything, and one that reads the parent.
        start({
            let mut command = Command::new("/usr/bin/sandbox-exec");
            command.args(["-p", "(version 1)(allow default)", "/bin/sleep"]);
            command
        }),
        start(fence(&layout.root).command("/bin/sleep")),
    ];
    // Each sleeps under its profile once sandbox-exec has applied it.
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(crate::seatbelt::kill_confined_to(&layout.ro));
    let swept = own.wait().unwrap();
    let spared: Vec<_> = others
        .iter_mut()
        .map(|child| {
            let running = child.try_wait().unwrap().is_none();
            let _ = child.kill();
            let _ = child.wait();
            running
        })
        .collect();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&swept),
        Some(libc::SIGKILL)
    );
    assert_eq!(spared, [true; 4]);
    assert!(!crate::seatbelt::kill_confined_to(
        &layout.root.join("gone")
    ));
}

#[test]
fn seatbelt_hardened_probe_entry() {
    let Some(mode) = std::env::var_os("RSI_1618_FORK_PROBE") else {
        return;
    };
    let port: u16 = std::env::var("RSI_1618_TCP_PORT").unwrap().parse().unwrap();
    assert!(already_confined());
    if mode == "hardened" {
        assert!(seatbelt_route::forks_denied());
        assert!(restrict_git_process().is_ok());
        // SAFETY: fork under (deny process-fork) returns -1 with EPERM and creates no child.
        let pid = unsafe { libc::fork() };
        assert_eq!(pid, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(std::thread::spawn(|| 42_u32).join().unwrap(), 42);
        let connect_err = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap_err();
        assert_eq!(
            connect_err.raw_os_error(),
            Some(libc::EPERM),
            "{connect_err}"
        );
        let bind_err = std::net::TcpListener::bind("127.0.0.1:0").unwrap_err();
        assert_eq!(bind_err.raw_os_error(), Some(libc::EPERM), "{bind_err}");
    } else if mode == "unhardened" {
        assert!(!seatbelt_route::forks_denied());
        assert_eq!(
            restrict_git_process().unwrap_err().raw_os_error(),
            Some(libc::ENOTRECOVERABLE)
        );
        // SAFETY: child test runs with --test-threads=1 before spawning threads and exits via _exit.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: immediate async-signal-safe exit for the forked test child.
            unsafe { libc::_exit(0) };
        }
        assert!(pid > 0, "{}", std::io::Error::last_os_error());
        let mut status = 0;
        // SAFETY: waits for the child forked above.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        let _stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    } else {
        panic!("unexpected probe mode: {mode:?}");
    }
}

#[test]
fn post_application_proof_verifies_fork_tcp_and_pthreads_1618() {
    let layout = layout();
    let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
    let exe_dir = exe.parent().unwrap().to_path_buf();
    let rules = vec![
        rule(Path::new("/usr"), true, false, WriteRights::None, true),
        rule(Path::new("/dev/null"), true, false, WriteRights::All, true),
        rule(&exe_dir, true, false, WriteRights::None, false),
        rule(&exe, true, true, WriteRights::None, false),
        rule(&layout.rw, true, false, WriteRights::All, false),
    ];
    let hardened = seatbelt_route::from_rules(&rules).unwrap();
    let unhardened = SeatbeltFence::compose(
        &SessionFsPolicy {
            grants: vec![
                FsGrant {
                    path: exe_dir,
                    access: FsAccess::Ro,
                    source: "rule".into(),
                },
                FsGrant {
                    path: exe.clone(),
                    access: FsAccess::Ro,
                    source: "rule".into(),
                },
                FsGrant {
                    path: layout.rw.clone(),
                    access: FsAccess::Rw,
                    source: "rule".into(),
                },
            ],
            ..SessionFsPolicy::default()
        },
        &Protected::default(),
        Some(std::slice::from_ref(&exe)),
        false,
    )
    .unwrap();
    let probe_args = [
        "--exact",
        "landlock::seatbelt_route_tests::seatbelt_hardened_probe_entry",
        "--test-threads=1",
        "--nocapture",
    ];
    if already_confined() {
        for fence in [&hardened, &unhardened] {
            let mut cmd = fence.command(&exe);
            cmd.args(probe_args)
                .env_clear()
                .current_dir(&layout.rw)
                .stdin(Stdio::null());
            assert_eq!(cmd.output().unwrap_err().raw_os_error(), Some(libc::EPERM));
        }
        emit_seatbelt_skip(
            "post_application_proof_verifies_fork_tcp_and_pthreads_1618",
            "already confined",
        );
        return;
    }
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port().to_string();
    for (fence, mode) in [(&hardened, "hardened"), (&unhardened, "unhardened")] {
        let mut cmd = fence.command(&exe);
        cmd.args(probe_args)
            .env_clear()
            .env("RSI_1618_FORK_PROBE", mode)
            .env("RSI_1618_TCP_PORT", &port)
            .current_dir(&layout.rw)
            .stdin(Stdio::null());
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{mode}: {output:?}");
    }
    drop(tcp);
}

fn developer_git_for_test() -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::canonicalize("/var/db/xcode_select_link")
        .into_iter()
        .chain(
            [
                "/Applications/Xcode.app/Contents/Developer",
                "/Library/Developer/CommandLineTools",
            ]
            .map(PathBuf::from),
        )
        .map(|dir| dir.join("usr/bin/git"))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        })
        .and_then(|candidate| std::fs::canonicalize(candidate).ok())
        .expect("macOS developer git must exist")
}

#[test]
fn from_rules_confines_developer_git_and_denies_fork_1618() {
    let layout = layout();
    let dev_git = developer_git_for_test();
    let rules = vec![
        rule(Path::new("/usr"), true, false, WriteRights::None, true),
        rule(Path::new("/bin"), true, false, WriteRights::None, true),
        rule(Path::new("/sbin"), true, false, WriteRights::None, true),
        rule(
            Path::new("/Library/Developer/CommandLineTools"),
            true,
            false,
            WriteRights::None,
            true,
        ),
        rule(
            Path::new("/Applications/Xcode.app"),
            true,
            false,
            WriteRights::None,
            true,
        ),
        rule(Path::new("/etc"), true, false, WriteRights::None, true),
        rule(&dev_git, true, true, WriteRights::None, true),
        rule(Path::new("/dev/null"), true, false, WriteRights::All, true),
        rule(&layout.rw, true, false, WriteRights::All, false),
    ];
    let fence = seatbelt_route::from_rules(&rules).unwrap();
    let run = |cwd: &Path, args: &[&str]| {
        let mut cmd = fence.command(&dev_git);
        cmd.args(args)
            .env_clear()
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(cwd)
            .stdin(Stdio::null());
        cmd.output()
    };
    let exec_path = run(Path::new("/"), &["--exec-path"]);
    if already_confined() {
        assert_eq!(exec_path.unwrap_err().raw_os_error(), Some(libc::EPERM));
        emit_seatbelt_skip(
            "from_rules_confines_developer_git_and_denies_fork_1618",
            "already confined",
        );
        return;
    }
    let exec_path = exec_path.unwrap();
    assert!(exec_path.status.success(), "{exec_path:?}");
    assert!(Path::new(String::from_utf8_lossy(&exec_path.stdout).trim()).is_absolute());
    let repo = layout.rw.join("repo");
    let repo_str = repo.to_string_lossy().into_owned();
    let init = run(&layout.rw, &["init", "-q", &repo_str]).unwrap();
    assert!(init.status.success(), "{init:?}");
    std::fs::write(repo.join("a.txt"), "ok\n").unwrap();
    let add = run(&repo, &["add", "a.txt"]).unwrap();
    assert!(add.status.success(), "{add:?}");
    let commit = run(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@rsi.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "commit",
            "-qm",
            "hardened",
        ],
    )
    .unwrap();
    assert!(commit.status.success(), "{commit:?}");
    let fsck = run(
        &repo,
        &[
            "-c",
            "core.multiPackIndex=false",
            "-c",
            "core.commitGraph=false",
            "fsck",
            "--full",
            "--no-references",
            "--no-reflogs",
            "--no-dangling",
            "--no-progress",
        ],
    )
    .unwrap();
    assert!(fsck.status.success(), "{fsck:?}");
    let alias = format!("alias.probe=!{}", dev_git.display());
    let probe = run(&layout.rw, &["-c", &alias, "probe", "--version"]).unwrap();
    assert!(!probe.status.success(), "{probe:?}");
    assert!(probe.stdout.is_empty(), "{probe:?}");
    let stderr = String::from_utf8_lossy(&probe.stderr);
    assert!(
        stderr.contains("cannot fork") && stderr.contains("Operation not permitted"),
        "{stderr}"
    );
}

// #1625: literal cwd dirs let macOS git getcwd(3) succeed while keeping working-tree files denied.
#[test]
fn from_rules_with_cwd_literals_allows_rev_parse_and_denies_worktree_files_1625() {
    let layout = layout();
    let dev_git = developer_git_for_test();
    let repo = layout.ro.join("worktree-repo");
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let init = Command::new(&dev_git)
        .args(["init", "-q"])
        .current_dir(&repo)
        .env_clear()
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(init.success());
    let secret = repo.join("README.md");
    std::fs::write(&secret, "operator-secret\n").unwrap();

    let symlink_dir = layout.ro.join("repo-link");
    std::os::unix::fs::symlink(&repo, &symlink_dir).unwrap();

    let git_dir = repo.join(".git");
    let rules = vec![
        rule(Path::new("/usr"), true, false, WriteRights::None, true),
        rule(Path::new("/bin"), true, false, WriteRights::None, true),
        rule(Path::new("/sbin"), true, false, WriteRights::None, true),
        rule(
            Path::new("/Library/Developer/CommandLineTools"),
            true,
            false,
            WriteRights::None,
            true,
        ),
        rule(
            Path::new("/Applications/Xcode.app"),
            true,
            false,
            WriteRights::None,
            true,
        ),
        rule(Path::new("/etc"), true, false, WriteRights::None, true),
        rule(&dev_git, true, true, WriteRights::None, true),
        rule(Path::new("/dev/null"), true, false, WriteRights::All, true),
        rule(&git_dir, true, false, WriteRights::None, false),
    ];

    assert!(seatbelt_route::from_rules_with_cwd_literals(&rules, &[symlink_dir]).is_err());
    assert!(
        seatbelt_route::from_rules_with_cwd_literals(&rules, std::slice::from_ref(&secret))
            .is_err()
    );

    let fence =
        seatbelt_route::from_rules_with_cwd_literals(&rules, &[repo.clone(), sub.clone()]).unwrap();
    let profile = fence.profile().to_str().unwrap();
    assert!(
        profile.contains(&format!(
            "(allow file-read-data (literal \"{}\"))",
            repo.display()
        )),
        "{profile}"
    );
    assert!(
        profile.contains(&format!(
            "(allow file-read-data (literal \"{}\"))",
            sub.display()
        )),
        "{profile}"
    );
    assert!(
        !profile.contains(&format!("(subpath \"{}\")", repo.display())),
        "working tree must never receive a subpath grant: {profile}"
    );

    if already_confined() {
        emit_seatbelt_skip(
            "from_rules_with_cwd_literals_allows_rev_parse_and_denies_worktree_files_1625",
            "already confined",
        );
        return;
    }
    for dir in [&repo, &sub] {
        let out = fence
            .command(&dev_git)
            .args(["rev-parse", "--is-inside-work-tree"])
            .env_clear()
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{dir:?}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true");
    }
    let mut cat_rules = rules;
    cat_rules.push(rule(
        Path::new("/bin/cat"),
        true,
        true,
        WriteRights::None,
        true,
    ));
    let cat_fence =
        seatbelt_route::from_rules_with_cwd_literals(&cat_rules, std::slice::from_ref(&repo))
            .unwrap();
    let denied = cat_fence
        .command("/bin/cat")
        .arg(&secret)
        .current_dir(&repo)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !denied.status.success(),
        "worktree file read must be denied: {denied:?}"
    );
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("Operation not permitted"),
        "{denied:?}"
    );
}

// #1629: fail-closed literal cwd validation rejects missing directories, root symlinks, user symlinks and regular files.
#[test]
fn from_rules_with_cwd_literals_rejects_missing_root_symlink_and_file_1629() {
    let layout = layout();
    let rules = explicit_rules(&layout);
    let missing = layout.root.join("missing-cwd-dir");
    let root_symlink = PathBuf::from("/tmp");
    let via_root_symlink = Path::new("/tmp")
        .join(layout.root.file_name().unwrap())
        .join("ro");
    let regular_file = layout.outside.join("secret");
    let user_symlink = layout.root.join("user-cwd-link");
    std::os::unix::fs::symlink(&layout.ro, &user_symlink).unwrap();

    for rejected in [
        missing,
        root_symlink,
        via_root_symlink,
        regular_file,
        user_symlink,
    ] {
        assert!(
            matches!(
                seatbelt_route::from_rules_with_cwd_literals(
                    &rules,
                    std::slice::from_ref(&rejected)
                ),
                Err(FenceError::Construction(_))
            ),
            "expected construction error for {}",
            rejected.display()
        );
    }

    let ok = seatbelt_route::from_rules_with_cwd_literals(&rules, std::slice::from_ref(&layout.ro))
        .unwrap();
    assert!(ok.profile().to_str().unwrap().contains(&format!(
        "(allow file-read-data (literal \"{}\"))",
        layout.ro.display()
    )));
}
