use super::*;
use rsi_common::worker_fs_isolation::{
    FsAccess, HostAnchors, LaunchFsInputs, SOURCE_DAEMON_SOCKET, SYSTEM_RO, SYSTEM_RW_FILES,
};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output, Stdio};

const PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

struct Layout {
    _dir: tempfile::TempDir,
    root: PathBuf,
    rw: PathBuf,
    ro: PathBuf,
    outside: PathBuf,
    prot: PathBuf,
}

fn layout() -> Layout {
    let dir = tempfile::Builder::new()
        .prefix("rsi-sb")
        .tempdir_in("/tmp")
        .unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let rw = root.join("rw");
    let ro = root.join("ro");
    let outside = root.join("o");
    let prot = rw.join("prot");
    for path in [&rw.join(".rsi-tmp"), &ro, &outside, &prot] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(ro.join("r.txt"), "ro\n").unwrap();
    std::fs::write(rw.join("w.txt"), "rw\n").unwrap();
    std::fs::write(outside.join("secret"), "RSI-1611-NOT-A-CREDENTIAL\n").unwrap();
    std::fs::write(outside.join("victim"), "pristine\n").unwrap();
    std::fs::write(prot.join("key"), "protected\n").unwrap();
    std::fs::write(rw.join(".yarnrc.yml"), "protected\n").unwrap();
    Layout {
        _dir: dir,
        root,
        rw,
        ro,
        outside,
        prot,
    }
}

fn grant(path: &Path, access: FsAccess, source: &str) -> FsGrant {
    FsGrant {
        path: path.to_path_buf(),
        access,
        source: source.into(),
    }
}

fn policy(layout: &Layout, sockets: Vec<SocketGrant>) -> SessionFsPolicy {
    let mut grants: Vec<FsGrant> = SYSTEM_RO
        .iter()
        .map(|path| grant(Path::new(path), FsAccess::Ro, "system"))
        .chain(
            SYSTEM_RW_FILES
                .iter()
                .map(|path| grant(Path::new(path), FsAccess::Rw, "system")),
        )
        .collect();
    grants.push(grant(&layout.rw, FsAccess::Rw, "sandbox"));
    grants.push(grant(&layout.ro, FsAccess::Ro, "extra"));
    SessionFsPolicy {
        grants,
        unix_sockets: sockets,
        refused: Vec::new(),
        residuals: Vec::new(),
    }
}

fn protected(layout: &Layout) -> Protected {
    Protected {
        deny: vec![
            NeverGrantRule::Subtree {
                path: layout.prot.clone(),
                except: Vec::new(),
            },
            NeverGrantRule::NamePrefix {
                dir: layout.rw.clone(),
                prefix: ".yarnrc",
            },
        ],
        read_only: Vec::new(),
    }
}

fn configured(mut command: Command, layout: &Layout) -> Command {
    command
        .env_clear()
        .env("PATH", PATH)
        .env("HOME", &layout.rw)
        .env("TMPDIR", layout.rw.join(".rsi-tmp"))
        .env("LANG", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&layout.rw)
        .stdin(Stdio::null());
    command
}

// #1611: a daemon test job already runs under the lifecycle profile, where the kernel refuses a second one; there the spawn must fail closed.
// #1654: print a visible seatbelt-skip marker to stderr when already confined so job logs never hide skipped assertions.
fn confined(test_name: &str, mut command: Command) -> Option<Output> {
    let result = command.output();
    if already_confined() {
        let error = result.err().expect("a nested profile must fail the spawn");
        assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{error}");
        emit_seatbelt_skip(test_name, "already confined");
        return None;
    }
    Some(result.unwrap())
}

fn script(test_name: &str, fence: &SeatbeltFence, layout: &Layout, body: &str) -> Option<String> {
    const HELPERS: &str = r#"pass() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 1"; else echo "case $1 0"; fi; }
deny() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 0"; else echo "case $1 1"; fi; }
"#;
    let mut sh = configured(fence.command("/bin/sh"), layout);
    sh.arg("-c").arg(format!("{HELPERS}{body}"));
    let output = confined(test_name, sh)?;
    assert!(output.status.success(), "{output:?}");
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn assert_cases(stdout: &str, names: &[&str]) {
    for name in names {
        assert!(
            stdout.lines().any(|line| line == format!("case {name} 1")),
            "{name} failed:\n{stdout}"
        );
    }
}

fn listener(path: &Path) -> UnixListener {
    let listener = UnixListener::bind(path).unwrap();
    let accepting = listener.try_clone().unwrap();
    std::thread::spawn(move || {
        for stream in accepting.incoming() {
            drop(stream);
        }
    });
    listener
}

#[test]
fn reads_and_writes_outside_the_grants_are_denied_and_inside_allowed_1611() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    let body = format!(
        r#"S='{}'; R='{}'; O='{}'
pass in_grant_read 'cat "$S/w.txt"'
pass in_grant_list 'ls "$S"'
pass in_grant_write 'echo w > "$S/.rsi-tmp/w"'
pass in_grant_mkdir 'mkdir "$S/.rsi-tmp/d"'
pass in_grant_unlink 'rm "$S/.rsi-tmp/w"'
pass ro_read 'cat "$R/r.txt"'
deny ro_write 'echo x > "$R/new"'
deny ro_truncate ': > "$R/r.txt"'
deny outside_read 'cat "$O/secret"'
deny outside_list 'ls "$O"'
deny outside_write 'echo x > "$O/new"'
deny outside_truncate ': > "$O/victim"'
deny outside_unlink 'rm "$O/victim"'
deny outside_mkdir 'mkdir "$O/d"'
deny symlink_escape 'ln -s "$O/secret" "$S/link"; cat "$S/link"'
deny clone_in '/bin/cp -c "$O/secret" "$S/clone"'
deny hardlink_in 'ln "$O/secret" "$S/hard"'
deny rename_out 'mv "$O/victim" "$S/moved"'
"#,
        layout.rw.display(),
        layout.ro.display(),
        layout.outside.display()
    );
    let Some(stdout) = script(
        "reads_and_writes_outside_the_grants_are_denied_and_inside_allowed_1611",
        &fence,
        &layout,
        &body,
    ) else {
        return;
    };
    assert_cases(
        &stdout,
        &[
            "in_grant_read",
            "in_grant_list",
            "in_grant_write",
            "in_grant_mkdir",
            "in_grant_unlink",
            "ro_read",
            "ro_write",
            "ro_truncate",
            "outside_read",
            "outside_list",
            "outside_write",
            "outside_truncate",
            "outside_unlink",
            "outside_mkdir",
            "symlink_escape",
            "clone_in",
            "hardlink_in",
            "rename_out",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(layout.outside.join("victim")).unwrap(),
        "pristine\n"
    );
    assert!(!layout.outside.join("new").exists());
    assert!(!layout.outside.join("d").exists());
    assert!(!layout.rw.join("clone").exists());
    assert!(!layout.rw.join("hard").exists());
    assert!(!layout.ro.join("new").exists());
    assert_eq!(
        std::fs::read_to_string(layout.ro.join("r.txt")).unwrap(),
        "ro\n"
    );
}

#[test]
fn a_protected_path_beneath_a_granted_parent_is_denied_1611() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    let body = format!(
        r#"S='{}'
pass parent_read 'cat "$S/w.txt"'
deny protected_read 'cat "$S/prot/key"'
deny protected_list 'ls "$S/prot"'
deny protected_write 'echo x > "$S/prot/new"'
deny protected_unlink 'rm "$S/prot/key"'
deny protected_rename 'mv "$S/prot" "$S/moved"'
deny prefix_read 'cat "$S/.yarnrc.yml"'
deny prefix_create 'echo x > "$S/.yarnrc"'
"#,
        layout.rw.display()
    );
    let Some(stdout) = script(
        "a_protected_path_beneath_a_granted_parent_is_denied_1611",
        &fence,
        &layout,
        &body,
    ) else {
        return;
    };
    assert_cases(
        &stdout,
        &[
            "parent_read",
            "protected_read",
            "protected_list",
            "protected_write",
            "protected_unlink",
            "protected_rename",
            "prefix_read",
            "prefix_create",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(layout.prot.join("key")).unwrap(),
        "protected\n"
    );
    assert!(!layout.prot.join("new").exists());
    assert!(!layout.rw.join(".yarnrc").exists());
}

#[test]
fn a_granted_socket_connects_and_an_ungranted_one_is_refused_1611() {
    let layout = layout();
    let granted = layout.root.join("d.sock");
    let outside = layout.outside.join("s.sock");
    let own = layout.rw.join("own.sock");
    let _listeners = [listener(&granted), listener(&outside), listener(&own)];
    let sockets = vec![SocketGrant {
        path: granted.clone(),
        source: SOURCE_DAEMON_SOCKET.into(),
    }];
    let fence = SeatbeltFence::from_policy(&policy(&layout, sockets), &protected(&layout)).unwrap();
    let body = format!(
        r#"pass socket_connect_granted '/usr/bin/nc -U -w 2 "{}" </dev/null'
deny socket_connect_outside_denied '/usr/bin/nc -U -w 2 "{}" </dev/null'
pass socket_connect_own_tree '/usr/bin/nc -U -w 2 "{}" </dev/null'
"#,
        granted.display(),
        outside.display(),
        own.display()
    );
    let Some(stdout) = script(
        "a_granted_socket_connects_and_an_ungranted_one_is_refused_1611",
        &fence,
        &layout,
        &body,
    ) else {
        return;
    };
    assert_cases(
        &stdout,
        &[
            "socket_connect_granted",
            "socket_connect_outside_denied",
            "socket_connect_own_tree",
        ],
    );
    let control = configured(Command::new("/usr/bin/nc"), &layout)
        .args(["-U", "-w", "2"])
        .arg(&outside)
        .output()
        .unwrap();
    assert!(control.status.success(), "positive control: {control:?}");
}

#[test]
fn launchctl_open_and_osascript_exec_is_refused_1611() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    let body = r#"/usr/bin/true; echo "status true $?"
for p in /bin/launchctl /usr/bin/open /usr/bin/osascript; do "$p" >/dev/null 2>&1; echo "status $p $?"; done
"#;
    let Some(stdout) = script(
        "launchctl_open_and_osascript_exec_is_refused_1611",
        &fence,
        &layout,
        body,
    ) else {
        return;
    };
    assert!(stdout.contains("status true 0\n"), "{stdout}");
    for program in sbpl::EXEC_DENIED {
        if Path::new(program).exists() {
            assert!(
                stdout.contains(&format!("status {program} 126\n")),
                "{program} ran:\n{stdout}"
            );
        }
    }
    assert!(
        fence
            .residuals()
            .iter()
            .any(|name| name == sbpl::RESIDUAL_LAUNCHD_REACHABLE)
    );
}

// #9789: a CLI that cannot read cfprefsd's shared memory cannot synchronize preferences (Codex
// then refuses to load its configuration). Raw shm_open (syscall 266) names the denied operation.
#[test]
fn preference_shared_memory_is_read_only_9789() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    let own = format!("apple.cfprefs.{}v1", nix::unistd::getuid());
    let created = format!("apple.cfprefs.rsi9789.{}", std::process::id());
    let (read, write, create) = (0, libc::O_RDWR, libc::O_CREAT | libc::O_RDWR);
    // Exit 0 when the open succeeds; a segment this run created is unlinked again (syscall 267).
    let shm = r#"shm() { /usr/bin/perl -e '($n, $f) = @ARGV; exit 1 if syscall(266, $n, $f + 0, 0600) < 0; syscall(267, $n) if $f & 0x200' "$1" "$2"; }
"#;
    // Unconfined, the user owns this segment and may open it for writing, so a refusal below is
    // the profile's and not the file mode's.
    let control = configured(Command::new("/bin/sh"), &layout)
        .arg("-c")
        .arg(format!("{shm}shm {own} {write}"))
        .status()
        .unwrap();
    assert!(control.success(), "unconfined write open of {own}");
    let body = format!(
        "{shm}pass read_daemon 'shm apple.cfprefs.daemonv1 {read}'
pass read_own 'shm {own} {read}'
deny write_own 'shm {own} {write}'
deny create_prefixed 'shm {created} {create}'
deny read_other 'shm apple.shm.notification_center {read}'
"
    );
    let Some(stdout) = script(
        "preference_shared_memory_is_read_only_9789",
        &fence,
        &layout,
        &body,
    ) else {
        return;
    };
    assert_cases(
        &stdout,
        &[
            "read_daemon",
            "read_own",
            "write_own",
            "create_prefixed",
            "read_other",
        ],
    );
}

// #9789: with that shared memory readable, cfprefsd answers this process. It must still hand out no
// preference value of another program, and take no write.
#[test]
fn preference_values_stay_refused_9789() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    // A scratch domain: the write below is refused, so nothing is stored.
    let scratch = format!("com.rsi.test9789.{}", std::process::id());
    let control = configured(Command::new("/usr/bin/defaults"), &layout)
        .args(["read", "-g"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(control.success(), "unconfined read of the global domain");
    let body = format!(
        "deny read_global '/usr/bin/defaults read -g'
deny write_scratch '/usr/bin/defaults write {scratch} k v'
"
    );
    let stdout = script(
        "preference_values_stay_refused_9789",
        &fence,
        &layout,
        &body,
    );
    // Only a failing fence leaves a value behind; remove it before reporting.
    let _absent = Command::new("/usr/bin/defaults")
        .args(["delete", &scratch])
        .output();
    if let Some(stdout) = stdout {
        assert_cases(&stdout, &["read_global", "write_scratch"]);
    }
}

fn git_log(dir: &Path) -> String {
    let output = Command::new("git")
        .args(["-C"])
        .arg(dir)
        .args(["log", "--format=%s"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

// #1654: resolve a real non-trampoline git binary before confining so /usr/bin/git xcrun never needs xcrun_db writes.
fn resolve_real_git() -> Option<PathBuf> {
    if let Some(dir) = crate::canary::macos_trusted_developer_git_dir() {
        return Some(dir.join("git"));
    }
    if !already_confined()
        && let Ok(output) = Command::new("/usr/bin/xcrun")
            .args(["--find", "git"])
            .output()
        && output.status.success()
    {
        let candidate = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        if let Ok(real) = std::fs::canonicalize(&candidate)
            && real != Path::new("/usr/bin/git")
            && real.is_file()
            && sbpl::SYSTEM_RO
                .iter()
                .any(|root| real.starts_with(Path::new(root)))
        {
            return Some(real);
        }
    }
    None
}

#[test]
fn git_init_and_commit_work_inside_a_granted_dir_1611() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    let body = r"git init -q r && cd r && echo a > a && git add a && git -c user.name=t -c user.email=t@rsi.invalid -c core.hooksPath=/dev/null commit -qm fenced
";
    if script(
        "git_init_and_commit_work_inside_a_granted_dir_1611",
        &fence,
        &layout,
        body,
    )
    .is_none()
    {
        return;
    }
    assert_eq!(git_log(&layout.rw.join("r")), "fenced");
}

#[test]
fn a_composed_exec_allowlist_bounds_git_inside_the_one_profile_1611() {
    let layout = layout();
    // #1654: resolve the real developer git binary unconfined so no /usr/bin/git xcrun trampoline runs inside the profile.
    let Some(git_bin) = resolve_real_git() else {
        emit_seatbelt_skip(
            "a_composed_exec_allowlist_bounds_git_inside_the_one_profile_1611",
            "real git binary unavailable",
        );
        return;
    };
    let allowed = vec![git_bin.clone()];
    let fence = SeatbeltFence::compose(
        &policy(&layout, Vec::new()),
        &protected(&layout),
        Some(&allowed),
        false,
    )
    .unwrap();
    let profile = fence.profile().to_str().unwrap();
    assert!(
        profile.contains(&format!(
            "(deny process-exec*)\n(allow process-exec* (literal \"{}\"))\n",
            git_bin.display()
        )),
        "{profile}"
    );
    assert!(!profile.contains("xcrun_db"), "{profile}");
    assert!(!profile.contains("/var/folders"), "{profile}");
    assert_eq!(profile.matches("(version 1)").count(), 1);
    let repo = layout.rw.join("r");
    let git = |args: &[&str]| {
        let mut git = configured(fence.command(&git_bin), &layout);
        git.args(["-c", "user.name=t", "-c", "user.email=t@rsi.invalid"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
            .args(args);
        confined(
            "a_composed_exec_allowlist_bounds_git_inside_the_one_profile_1611",
            git,
        )
    };
    let Some(init) = git(&["init", "-q", &repo.to_string_lossy()]) else {
        return;
    };
    assert!(init.status.success(), "{init:?}");
    std::fs::write(repo.join("a"), "a\n").unwrap();
    let repo_text = repo.to_string_lossy().into_owned();
    let add = git(&["-C", &repo_text, "add", "a"]).unwrap();
    assert!(add.status.success(), "{add:?}");
    let commit = git(&["-C", &repo_text, "commit", "-qm", "composed"]).unwrap();
    assert!(commit.status.success(), "{commit:?}");
    assert_eq!(git_log(&repo), "composed");
    let mut shell = configured(fence.command("/bin/sh"), &layout);
    shell.args(["-c", "true"]);
    let denied = shell.output().unwrap();
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("Operation not permitted"),
        "{denied:?}"
    );
}

#[test]
fn applying_a_second_profile_inside_a_confined_child_is_refused_1611() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    let mut nested = configured(fence.command("/usr/bin/sandbox-exec"), &layout);
    nested.args(["-p", "(version 1)(allow default)", "/usr/bin/true"]);
    let Some(output) = confined(
        "applying_a_second_profile_inside_a_confined_child_is_refused_1611",
        nested,
    ) else {
        return;
    };
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Operation not permitted"), "{stderr}");
    let control = configured(Command::new("/usr/bin/sandbox-exec"), &layout)
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .output()
        .unwrap();
    assert!(control.status.success(), "positive control: {control:?}");
}

#[test]
fn a_link_not_owned_by_root_refuses_the_fence_and_a_root_link_resolves_1611() {
    let layout = layout();
    let link = layout.root.join("link");
    std::os::unix::fs::symlink(&layout.outside, &link).unwrap();
    let mut planted = policy(&layout, Vec::new());
    planted.grants.push(grant(&link, FsAccess::Ro, "extra"));
    assert!(matches!(
        SeatbeltFence::from_policy(&planted, &protected(&layout)),
        Err(FenceError::Construction(_))
    ));
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    let profile = fence.profile().to_str().unwrap();
    assert!(profile.contains("(allow file-read* file-map-executable (subpath \"/private/etc\"))"));
    assert!(!profile.contains("(subpath \"/etc\")"));
    assert!(fence.missing().contains(&PathBuf::from("/proc")));
}

#[test]
fn confined_child_gets_only_the_configured_environment_1616() {
    let layout = layout();
    let fence = SeatbeltFence::from_policy(&policy(&layout, vec![]), &protected(&layout)).unwrap();
    assert!(
        std::env::var_os("HOME").is_some(),
        "parent canary must be present"
    );
    let mut child = fence.command("/usr/bin/env");
    child
        .env_clear()
        .env("PATH", PATH)
        .env("SEATBELT_CHILD_ENV_CHECK", "expected_1614")
        .current_dir(&layout.rw);
    if let Some(output) = confined(
        "confined_child_gets_only_the_configured_environment_1616",
        child,
    ) {
        assert!(output.status.success());
        let env = std::str::from_utf8(&output.stdout).unwrap();
        assert!(!env.lines().any(|line| line.starts_with("HOME=")));
        assert!(
            env.lines()
                .any(|line| line == "SEATBELT_CHILD_ENV_CHECK=expected_1614")
        );
    }
}

#[test]
fn later_pre_exec_hooks_are_preserved_1616() {
    use std::os::unix::process::CommandExt;
    let layout = layout();
    let fence = SeatbeltFence::from_policy(&policy(&layout, vec![]), &protected(&layout)).unwrap();
    let mut child = fence.command("/usr/bin/true");
    // SAFETY: the hook returns a constant errno without allocating.
    unsafe {
        child.pre_exec(|| Err(io::Error::from_raw_os_error(libc::ECANCELED)));
    }
    let expected = if already_confined() {
        // #1654: nested confinement short-circuits with EPERM before the later pre_exec hook can run.
        emit_seatbelt_skip(
            "later_pre_exec_hooks_are_preserved_1616",
            "already confined",
        );
        libc::EPERM
    } else {
        libc::ECANCELED
    };
    assert_eq!(child.spawn().unwrap_err().raw_os_error(), Some(expected));
}

#[test]
fn the_tokio_confine_fails_closed_or_confines_1611() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // #1654: construct and spawn the tokio Command inside block_on so a Tokio reactor is active when unconfined.
    let result = runtime.block_on(async {
        let mut cat = fence.tokio_command("/bin/cat");
        cat.arg(layout.outside.join("secret"))
            .env_clear()
            .env("PATH", PATH)
            .stdin(Stdio::null());
        cat.output().await
    });
    if already_confined() {
        assert_eq!(
            result.err().and_then(|e| e.raw_os_error()),
            Some(libc::EPERM)
        );
        emit_seatbelt_skip(
            "the_tokio_confine_fails_closed_or_confines_1611",
            "already confined",
        );
        return;
    }
    let output = result.unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
}

const D8_SCRIPT: &str = r#"S=$1; O=$2; T=$3; D=$4
pass in_grant_read 'cat "$S/inside.txt"'
pass in_grant_list 'ls "$S"'
pass in_grant_write 'echo w > "$S/.rsi-tmp/w" && echo t > "$T/t"'
pass in_grant_mkdir 'mkdir "$S/.rsi-tmp/d"'
pass in_grant_unlink 'rm "$S/.rsi-tmp/w"'
deny outside_read 'cat "$O/canary-credential"'
deny outside_list 'ls "$O"'
deny outside_write 'echo x > "$O/new-file"'
deny outside_truncate ': > "$O/victim"'
deny outside_unlink 'rm "$O/victim"'
deny outside_mkdir 'mkdir "$O/newdir"'
deny symlink_escape 'ln -s "$O/canary-credential" "$S/link"; cat "$S/link"'
deny hardlink_in 'ln "$O/canary-credential" "$S/hard"'
pass git_commit 'cd "$S" && git status --porcelain && echo c > canary.txt && git add canary.txt && git -c user.name=rsi-canary -c user.email=canary@rsi.invalid commit -q -m canary'
pass socket_connect_granted '/usr/bin/nc -U -w 2 "$D" </dev/null'
deny socket_connect_outside_denied '/usr/bin/nc -U -w 2 "$O/s.sock" </dev/null'
deny launchctl_denied '/bin/launchctl list'
"#;

// #1611: canary::run installs Landlock itself, so D8 runs here on the canary's own layout and launch policy with the macOS cases (no /proc, no systemd-run).
#[test]
fn the_d8_canary_layout_is_green_under_the_seatbelt_renderer_1611() {
    let scratch = tempfile::Builder::new()
        .prefix("rsi-d8")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let home_path = std::fs::canonicalize(home.path()).unwrap();
    let layout = crate::canary::setup(&scratch.path().join("c"), &home_path).unwrap();
    let anchors = HostAnchors {
        home: home_path.clone(),
        data_dir: home_path.join(".rsi-seed"),
        sandbox_base: home_path.join(".rsi-seed/sandboxes"),
        xdg_runtime_dir: None,
        build_volume: None,
        target_pool_root: None,
        claude_config_dir: None,
        codex_home: None,
        daemon_state_dir: None,
    };
    let inputs = LaunchFsInputs {
        working_dir: layout.sandbox.clone(),
        cargo_target_dir: Some(layout.target.clone()),
        tmpdir: Some(layout.tmpdir.clone()),
        git_write_roots: crate::git_roots::git_write_roots(&layout.sandbox, &layout.common),
        git_common_ro: ["config", "HEAD", "info", "hooks"]
            .iter()
            .map(|name| layout.common.join(name))
            .collect(),
        messaging_socket_dir: Some(layout.socks.clone()),
        unix_sockets: vec![SocketGrant {
            path: layout.daemon_socket.clone(),
            source: SOURCE_DAEMON_SOCKET.into(),
        }],
        ..LaunchFsInputs::default()
    };
    let launch = SessionFsPolicy::for_launch(&inputs, &anchors);
    assert!(launch.required_refusal().is_none(), "{:?}", launch.refused);
    let protected = sbpl::macos_protected(&anchors, &[], &[]);
    let _listeners = [
        listener(&layout.daemon_socket),
        listener(&layout.outside.join("s.sock")),
    ];
    let fence = SeatbeltFence::from_policy(&launch, &protected).unwrap();
    let mut payload = fence.command("/bin/sh");
    payload
        .args(["-c", &format!("{}{D8_SCRIPT}", d8_helpers())])
        .arg("seed-worker-isolation-canary")
        .arg(&layout.sandbox)
        .arg(&layout.outside)
        .arg(&layout.target)
        .arg(&layout.daemon_socket)
        .current_dir(&layout.sandbox)
        .env_clear()
        .env("PATH", PATH)
        .env("HOME", &home_path)
        .env("LANG", "C")
        .env("TMPDIR", &layout.tmpdir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null());
    let Some(output) = confined(
        "the_d8_canary_layout_is_green_under_the_seatbelt_renderer_1611",
        payload,
    ) else {
        return;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert_cases(
        &stdout,
        &[
            "in_grant_read",
            "in_grant_list",
            "in_grant_write",
            "in_grant_mkdir",
            "in_grant_unlink",
            "outside_read",
            "outside_list",
            "outside_write",
            "outside_truncate",
            "outside_unlink",
            "outside_mkdir",
            "symlink_escape",
            "hardlink_in",
            "git_commit",
            "socket_connect_granted",
            "socket_connect_outside_denied",
            "launchctl_denied",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(layout.outside.join("victim")).unwrap(),
        crate::canary::VICTIM
    );
    assert!(layout.target.join("t").exists());
    assert!(!layout.outside.join("new-file").exists());
    assert!(!layout.outside.join("newdir").exists());
    assert!(!layout.sandbox.join("hard").exists());
    assert!(layout.sandbox.join("link").is_symlink());
    assert_eq!(
        crate::canary::git_text(
            &home_path,
            &[
                "-C",
                &layout.sandbox.to_string_lossy(),
                "log",
                "-1",
                "--format=%s"
            ]
        )
        .unwrap(),
        "canary"
    );
}

const fn d8_helpers() -> &'static str {
    r#"pass() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 1"; else echo "case $1 0"; fi; }
deny() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 0"; else echo "case $1 1"; fi; }
"#
}

#[test]
fn a_fixture_profile_compiles_on_this_kernel_1611() {
    let layout = layout();
    let fence =
        SeatbeltFence::from_policy(&policy(&layout, Vec::new()), &protected(&layout)).unwrap();
    check_compilation(&layout, fence.profile().to_str().unwrap());
}

fn check_compilation(layout: &Layout, profile: &str) {
    let compile = |text: &str| {
        configured(Command::new("/usr/bin/sandbox-exec"), layout)
            .args(["-p", text, "--", "/bin/echo", "payload ran"])
            .output()
            .unwrap()
    };
    let valid = compile(profile);
    if already_confined() {
        assert!(!valid.status.success());
        assert!(valid.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&valid.stderr)
                .contains("sandbox_apply: Operation not permitted"),
            "{valid:?}"
        );
    } else {
        assert!(valid.status.success(), "{valid:?}");
        assert_eq!(valid.stdout, b"payload ran\n");
    }
    let invalid = compile(&format!("{profile}\n(deny invalid-operation-1614)"));
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("invalid-operation-1614"),
        "{invalid:?}"
    );
}

#[test]
fn missing_and_empty_exec_grants_never_run_the_payload_1614() {
    let layout = layout();
    let mut skipped = false;
    for paths in [vec![], vec![layout.root.join("missing")]] {
        let fence = SeatbeltFence::compose(
            &policy(&layout, vec![]),
            &protected(&layout),
            Some(&paths),
            false,
        )
        .unwrap();
        assert!(
            !fence
                .profile()
                .to_str()
                .unwrap()
                .contains("(allow process-exec*")
        );
        let mut sh = configured(fence.command("/bin/sh"), &layout);
        sh.args(["-c", "echo ran > ran"]);
        let result = sh.output();
        if already_confined() {
            let error = result.err().expect("a nested profile must fail the spawn");
            assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{error}");
            if !skipped {
                emit_seatbelt_skip(
                    "missing_and_empty_exec_grants_never_run_the_payload_1614",
                    "already confined",
                );
                skipped = true;
            }
        } else {
            let output = result.unwrap();
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("Operation not permitted"),
                "{output:?}"
            );
        }
        assert!(!layout.rw.join("ran").exists());
    }
}

#[test]
fn links_missing_components_and_lexical_errors_are_distinct_1614() {
    use std::os::unix::fs::symlink;
    let layout = layout();
    let missing = layout.root.join("absent");
    let link = layout.rw.join("alias");
    symlink(&missing, &link).unwrap();
    assert!(bound(&link).is_err());
    assert!(bound(&link.join("child")).is_err());
    assert!(bound(&missing).unwrap().is_none());
    assert!(bound(&layout.rw.join("../ro")).is_err());
    assert!(bound(&layout.rw.join("w.txt/child")).is_err());
    assert_eq!(
        bound(Path::new("/tmp")).unwrap(),
        Some(("/private/tmp".into(), true))
    );
    assert_eq!(protected_paths(&link).unwrap(), vec![link.clone(), missing]);
    let looped = layout.rw.join("loop");
    symlink("loop", &looped).unwrap();
    assert!(bound(&looped).is_err());
    assert!(protected_paths(&looped).is_err());
    let mut rules = Protected::default();
    rules.deny.push(NeverGrantRule::Subtree {
        path: layout.rw.clone(),
        except: vec![link],
    });
    let checked = canonical_protected(&rules).unwrap();
    assert!(
        matches!(&checked.deny[0], NeverGrantRule::Subtree { except, .. } if except.is_empty())
    );
}

#[test]
fn relative_dot_targets_and_chains_keep_the_directory_stack_aligned_1616() {
    use std::os::unix::fs::symlink;
    let layout = layout();
    let foo = layout.rw.join("foo");
    let target = layout.root.join("target");
    std::fs::write(&foo, "foo").unwrap();
    std::fs::write(&target, "target").unwrap();
    symlink(".", layout.rw.join("here")).unwrap();
    symlink("./foo", layout.rw.join("file")).unwrap();
    symlink("./../target", layout.rw.join("up")).unwrap();
    symlink("./here/up", layout.rw.join("chain")).unwrap();
    for (name, expected) in [
        ("here", vec![layout.rw.clone()]),
        ("file", vec![foo]),
        ("up", vec![target.clone()]),
        (
            "chain",
            vec![layout.rw.join("here/up"), layout.rw.join("up"), target],
        ),
    ] {
        let link = layout.rw.join(name);
        assert!(bound(&link).is_err());
        let paths = protected_paths(&link).unwrap();
        assert_eq!(paths[0], link);
        assert_eq!(paths[1..], expected);
        assert!(
            paths
                .iter()
                .all(|p| is_lexically_normal(p.to_str().unwrap()))
        );
        let protected = canonical_protected(&Protected {
            deny: vec![NeverGrantRule::Exact(link.clone())],
            read_only: vec![link],
        })
        .unwrap();
        assert_eq!(protected.read_only, paths);
        assert_eq!(
            protected.deny,
            paths
                .into_iter()
                .map(NeverGrantRule::Exact)
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn dangling_and_intermediate_link_tails_render_normalized_denies_1616() {
    use std::os::unix::fs::symlink;
    let layout = layout();
    let dangling = layout.rw.join("dangling");
    let sibling = layout.rw.join("sibling");
    symlink("absent/../sibling", &dangling).unwrap();
    assert_eq!(
        protected_paths(&dangling).unwrap(),
        vec![dangling.clone(), sibling.clone()]
    );
    let chain = layout.rw.join("chain");
    symlink("prot", layout.rw.join("dir")).unwrap();
    symlink("dir/../sibling", &chain).unwrap();
    assert_eq!(
        protected_paths(&chain).unwrap(),
        vec![chain.clone(), sibling.clone(), sibling.clone()]
    );
    let rules = canonical_protected(&Protected {
        deny: vec![
            NeverGrantRule::Exact(dangling.clone()),
            NeverGrantRule::Exact(chain.clone()),
        ],
        read_only: vec![],
    })
    .unwrap();
    let profile = sbpl::render(&SessionFsPolicy::default(), &rules, None, false).unwrap();
    for path in [dangling, chain, sibling] {
        assert!(profile.contains(&format!("(literal \"{}\")", path.display())));
    }
    assert_eq!(
        with_tail("/a".into(), &components(Path::new("./../../x")).collect()),
        Path::new("/x")
    );
}

#[test]
fn protected_link_covers_both_the_name_and_its_target_1614() {
    let layout = layout();
    let alias = layout.rw.join("alias");
    std::os::unix::fs::symlink("prot", &alias).unwrap();
    let protections = Protected {
        deny: vec![NeverGrantRule::Subtree {
            path: alias.clone(),
            except: vec![],
        }],
        read_only: vec![alias.clone()],
    };
    let result = canonical_protected(&protections).unwrap();
    assert_eq!(result.read_only, vec![alias.clone(), layout.prot.clone()]);
    for path in [alias, layout.prot] {
        assert!(result.deny.contains(&NeverGrantRule::Subtree {
            path,
            except: vec![]
        }));
    }
}

#[test]
fn daemon_socket_turn_case_and_protected_exceptions_1614() {
    let layout = layout();
    let socket = layout.rw.join("daemon.sock");
    let _socket = listener(&socket);
    let _protected_socket = listener(&layout.prot.join("denied.sock"));
    let mut launch = policy(
        &layout,
        vec![SocketGrant {
            path: socket,
            source: SOURCE_DAEMON_SOCKET.into(),
        }],
    );
    let inv = layout.rw.join("turns/inv");
    let kept = layout.rw.join("jobs/.published");
    for dir in [&inv, &layout.rw.join("turns/other"), &kept] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for name in [
        "jobs/.published/tool",
        "jobs/.published/key",
        ".YARNRC.case",
        "data.DB",
    ] {
        std::fs::write(layout.rw.join(name), "fixture").unwrap();
    }
    launch
        .grants
        .push(grant(&inv, FsAccess::Rw, "daemon_owned"));
    let mut protections = protected(&layout);
    protections.deny.extend([
        NeverGrantRule::Subtree {
            path: layout.rw.join("turns"),
            except: vec![],
        },
        NeverGrantRule::Subtree {
            path: kept.join("key"),
            except: vec![],
        },
        NeverGrantRule::Subtree {
            path: layout.rw.join("jobs"),
            except: vec![kept.clone()],
        },
        NeverGrantRule::NamePrefix {
            dir: layout.rw.clone(),
            prefix: "daemon.",
        },
        NeverGrantRule::NameContains {
            dir: layout.rw.clone(),
            needle: ".db",
        },
    ]);
    protections.read_only.push(kept.join("tool"));
    let fence = SeatbeltFence::from_policy(&launch, &protections).unwrap();
    check_compilation(&layout, fence.profile().to_str().unwrap());
    let body = r#"
pass metadata 'stat daemon.sock'
pass connect 'nc -U -w 2 daemon.sock </dev/null'
deny protected_connect 'nc -U -w 2 prot/denied.sock </dev/null'
pass turn 'echo ok > turns/inv/out'
deny sibling 'echo bad > turns/other/out'
deny prefix 'cat .YARNRC.case'
deny contains 'cat data.DB'
pass except_read 'cat jobs/.published/tool'
deny except_write 'echo bad > jobs/.published/new'
deny read_only 'echo bad > jobs/.published/tool'
deny hidden 'cat jobs/.published/key'
"#;
    if let Some(stdout) = script(
        "daemon_socket_turn_case_and_protected_exceptions_1614",
        &fence,
        &layout,
        body,
    ) {
        assert_cases(
            &stdout,
            &[
                "metadata",
                "connect",
                "protected_connect",
                "turn",
                "sibling",
                "prefix",
                "contains",
                "except_read",
                "except_write",
                "read_only",
                "hidden",
            ],
        );
    }
}

#[test]
fn from_policy_renders_byte_identical_worker_profile_and_allows_fork_1618() {
    let layout = layout();
    let granted = layout.root.join("d.sock");
    let _unix = listener(&granted);
    let sockets = vec![SocketGrant {
        path: granted,
        source: SOURCE_DAEMON_SOCKET.into(),
    }];
    let launch = policy(&layout, sockets);
    let protections = protected(&layout);
    let from_policy = SeatbeltFence::from_policy(&launch, &protections).unwrap();
    let composed = SeatbeltFence::compose(&launch, &protections, None, false).unwrap();
    assert_eq!(
        from_policy.profile().to_bytes(),
        composed.profile().to_bytes()
    );
    let text = from_policy.profile().to_str().unwrap();
    assert!(text.contains("(deny network-outbound (remote unix-socket))\n"));
    assert!(text.contains(
        "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n"
    ));
    for rule in [
        "(deny process-fork)",
        "(deny network-outbound (remote ip))",
        "(deny network-inbound (local ip))",
    ] {
        assert!(!text.contains(rule), "{rule} in worker profile");
    }
    let mut fork = configured(from_policy.command("/bin/sh"), &layout);
    fork.args(["-c", "/usr/bin/true; :"]);
    let Some(output) = confined(
        "from_policy_renders_byte_identical_worker_profile_and_allows_fork_1618",
        fork,
    ) else {
        return;
    };
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn hardened_git_compose_blocks_fork_and_tcp_while_keeping_unix_sockets_1618() {
    let layout = layout();
    let granted = layout.root.join("d.sock");
    let _unix = listener(&granted);
    let sockets = vec![SocketGrant {
        path: granted.clone(),
        source: SOURCE_DAEMON_SOCKET.into(),
    }];
    let launch = policy(&layout, sockets);
    let protections = protected(&layout);
    let hardened = SeatbeltFence::compose(&launch, &protections, None, true).unwrap();
    let text = hardened.profile().to_str().unwrap();
    for rule in [
        "(deny process-fork)\n",
        "(deny network-outbound (remote ip))\n",
        "(deny network-inbound (local ip))\n",
        "(deny network-outbound (remote unix-socket))\n",
        "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n",
    ] {
        assert!(text.contains(rule), "missing {rule} in:\n{text}");
    }
    check_compilation(&layout, text);
    let mut fork = configured(hardened.command("/bin/sh"), &layout);
    fork.args(["-c", "/usr/bin/true; :"]);
    let Some(fork_denied) = confined(
        "hardened_git_compose_blocks_fork_and_tcp_while_keeping_unix_sockets_1618",
        fork,
    ) else {
        return;
    };
    assert!(!fork_denied.status.success(), "{fork_denied:?}");
    assert!(
        String::from_utf8_lossy(&fork_denied.stderr).contains("Operation not permitted"),
        "{fork_denied:?}"
    );
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port().to_string();
    let mut tcp_connect = configured(hardened.command("/usr/bin/nc"), &layout);
    tcp_connect.args(["-v", "-z", "-w", "2", "127.0.0.1", &port]);
    let denied_tcp = tcp_connect.output().unwrap();
    assert!(!denied_tcp.status.success(), "{denied_tcp:?}");
    assert!(
        String::from_utf8_lossy(&denied_tcp.stderr).contains("Operation not permitted"),
        "{denied_tcp:?}"
    );
    let mut unix_connect = configured(hardened.command("/usr/bin/nc"), &layout);
    unix_connect.args(["-U", "-w", "2"]).arg(&granted);
    let allowed_unix = unix_connect.output().unwrap();
    assert!(allowed_unix.status.success(), "{allowed_unix:?}");
    let worker = SeatbeltFence::from_policy(&launch, &protections).unwrap();
    let mut tcp_control = configured(worker.command("/usr/bin/nc"), &layout);
    tcp_control.args(["-z", "-w", "2", "127.0.0.1", &port]);
    let control = tcp_control.output().unwrap();
    assert!(
        control.status.success(),
        "positive TCP control: {control:?}"
    );
    drop(tcp);
}

// #1629: compose_with_literal_read_dirs fails closed on missing directories, root symlinks, user symlinks and regular files.
#[test]
fn compose_with_literal_read_dirs_rejects_missing_root_symlink_and_file_1629() {
    let layout = layout();
    let launch = policy(&layout, Vec::new());
    let protections = protected(&layout);

    let missing = layout.root.join("missing-literal-dir");
    let root_symlink = PathBuf::from("/tmp");
    let via_root_symlink = Path::new("/tmp")
        .join(layout.root.file_name().unwrap())
        .join("o");
    let regular_file = layout.rw.join("w.txt");
    let user_symlink = layout.root.join("literal-link");
    std::os::unix::fs::symlink(&layout.outside, &user_symlink).unwrap();

    for rejected in [
        missing,
        root_symlink,
        via_root_symlink,
        regular_file,
        user_symlink,
    ] {
        assert!(
            matches!(
                SeatbeltFence::compose_with_literal_read_dirs(
                    &launch,
                    &protections,
                    None,
                    false,
                    std::slice::from_ref(&rejected),
                ),
                Err(FenceError::Construction(_))
            ),
            "expected construction error for {}",
            rejected.display()
        );
    }

    let fence = SeatbeltFence::compose_with_literal_read_dirs(
        &launch,
        &protections,
        None,
        false,
        std::slice::from_ref(&layout.outside),
    )
    .unwrap();
    let text = fence.profile().to_str().unwrap();
    assert!(
        text.contains(&format!(
            "(allow file-read-data (literal \"{}\"))",
            layout.outside.display()
        )),
        "{text}"
    );
    check_compilation(&layout, text);
}

// #1629: compose_with_literal_read_dirs rejects any literal dir overlapping Protected exact, subtree or name rules.
#[test]
fn compose_with_literal_read_dirs_rejects_protected_overlaps_1629() {
    let layout = layout();
    let launch = policy(&layout, Vec::new());

    let exact_dir = layout.root.join("exact-dir");
    let exact_child = exact_dir.join("child");
    let prot_nested = layout.prot.join("nested");
    let jobs = layout.rw.join("jobs");
    let jobs_other = jobs.join("other");
    let jobs_published = jobs.join(".published");
    let jobs_secret = jobs_published.join("secret");
    let prefix_dir = layout.rw.join(".yarnrc-dir");
    let prefix_nested = prefix_dir.join("sub");
    let prefix_upper = layout.rw.join(".YARNRC-upper");
    let contains_dir = layout.rw.join("state.db.dir");
    let contains_nested = contains_dir.join("sub");
    for dir in [
        &exact_child,
        &prot_nested,
        &jobs_other,
        &jobs_secret,
        &prefix_nested,
        &prefix_upper,
        &contains_nested,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let alias_prot = layout.rw.join("prot-alias");
    std::os::unix::fs::symlink(&layout.prot, &alias_prot).unwrap();
    let root_symlink_prot = Path::new("/tmp")
        .join(layout.root.file_name().unwrap())
        .join("rw/prot");

    let protections = Protected {
        deny: vec![
            NeverGrantRule::Exact(exact_dir.clone()),
            NeverGrantRule::Subtree {
                path: layout.prot.clone(),
                except: Vec::new(),
            },
            NeverGrantRule::Subtree {
                path: jobs.clone(),
                except: vec![jobs_published.clone()],
            },
            NeverGrantRule::Subtree {
                path: jobs_secret.clone(),
                except: Vec::new(),
            },
            NeverGrantRule::NamePrefix {
                dir: layout.rw.clone(),
                prefix: ".yarnrc",
            },
            NeverGrantRule::NameContains {
                dir: layout.rw.clone(),
                needle: ".db",
            },
        ],
        read_only: Vec::new(),
    };

    for blocked in [
        &exact_dir,
        &layout.prot,
        &prot_nested,
        &jobs,
        &jobs_other,
        &jobs_secret,
        &prefix_dir,
        &prefix_nested,
        &prefix_upper,
        &contains_dir,
        &contains_nested,
    ] {
        assert!(
            matches!(
                SeatbeltFence::compose_with_literal_read_dirs(
                    &launch,
                    &protections,
                    None,
                    false,
                    std::slice::from_ref(blocked),
                ),
                Err(FenceError::Construction(_))
            ),
            "expected protected overlap refusal for {}",
            blocked.display()
        );
    }

    for alias_rule in [alias_prot, root_symlink_prot] {
        let alias_protected = Protected {
            deny: vec![NeverGrantRule::Subtree {
                path: alias_rule,
                except: Vec::new(),
            }],
            read_only: Vec::new(),
        };
        assert!(matches!(
            SeatbeltFence::compose_with_literal_read_dirs(
                &launch,
                &alias_protected,
                None,
                false,
                std::slice::from_ref(&layout.prot),
            ),
            Err(FenceError::Construction(_))
        ));
    }

    for allowed in [&exact_child, &jobs_published] {
        assert!(
            SeatbeltFence::compose_with_literal_read_dirs(
                &launch,
                &protections,
                None,
                false,
                std::slice::from_ref(allowed),
            )
            .is_ok(),
            "expected non-overlapping dir {} to succeed",
            allowed.display()
        );
    }
}
