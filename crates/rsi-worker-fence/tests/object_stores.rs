#[cfg(target_os = "linux")]
use rsi_common::worker_fs_isolation::{FsAccess, FsGrant, SessionFsPolicy};
#[cfg(target_os = "linux")]
use rsi_worker_fence::landlock::{
    LandlockFence, bind_object_store, kernel_abi, reserve_object_stores,
};
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;

#[cfg(target_os = "linux")]
#[test]
fn only_own_objects_and_never_write_or_execute() {
    if kernel_abi().unwrap_or(0) < 3 {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let base = home.join("object-stores");
    assert!(reserve_object_stores(&base));
    let make = |key: &str| {
        let root = home.join(key);
        let objects = base.join(key.repeat(64)).join("repo/objects");
        fs::create_dir_all(&objects).unwrap();
        let bare = objects.parent().unwrap();
        fs::create_dir_all(bare.join("refs/heads")).unwrap();
        for name in ["HEAD", "config", "refs/heads/main"] {
            fs::write(bare.join(name), "private").unwrap();
        }
        fs::create_dir_all(root.join(".git/objects/info")).unwrap();
        fs::write(objects.join("blob"), key).unwrap();
        fs::copy("/usr/bin/true", objects.join("executable")).unwrap();
        assert!(bind_object_store(&root, &objects));
        (root, objects)
    };
    let (a, first) = make("a");
    let (b, second) = make("b");
    let grant = |path: &Path, source: &str| FsGrant {
        path: path.to_owned(),
        access: FsAccess::Rw,
        source: source.into(),
    };
    for (root, own, other) in [(&a, &first, &second), (&b, &second, &first)] {
        assert!(!bind_object_store(root, other));
        fs::write(
            root.join(".git/objects/info/alternates"),
            other.as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        let mut policy = SessionFsPolicy {
            grants: vec![grant(root, "sandbox")],
            ..Default::default()
        };
        let fence = LandlockFence::from_policy(&policy).unwrap();
        fence
            .run_confined(|| {
                fs::write(root.join("ok"), "ok").unwrap();
                assert!(fs::read(own.join("blob")).is_ok());
                assert!(fs::read_dir(own).is_ok());
                let bare = own.parent().unwrap();
                assert_eq!(
                    fs::read_dir(bare).unwrap_err().kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                for name in ["HEAD", "config", "refs/heads/main"] {
                    assert_eq!(
                        fs::read(bare.join(name)).unwrap_err().kind(),
                        std::io::ErrorKind::PermissionDenied
                    );
                }
                assert!(fs::read(other.join("blob")).is_err());
                for path in [own, other] {
                    assert!(fs::write(path.join("new"), "x").is_err());
                    assert!(fs::write(path.join("blob"), "x").is_err());
                    assert!(fs::remove_file(path.join("blob")).is_err());
                    assert!(fs::hard_link(path.join("blob"), root.join("link")).is_err());
                }
            })
            .unwrap();
        let mut command = std::process::Command::new(own.join("executable"));
        for path in [&base, own, other, &home] {
            policy.grants.push(grant(path, "extra"));
            assert!(LandlockFence::from_policy(&policy).is_err());
            policy.grants.pop();
        }
        // Grant the loader so EACCES proves the file itself lacks EXECUTE.
        for path in ["/usr", "/lib64", "/lib"] {
            policy.grants.push(FsGrant {
                access: FsAccess::Ro,
                ..grant(Path::new(path), "system")
            });
        }
        LandlockFence::from_policy(&policy)
            .unwrap()
            .confine_std(&mut command);
        assert_eq!(
            command.output().unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}

// #1646: live macOS Seatbelt object-store verification (skips live sandbox-exec when already confined).
#[cfg(target_os = "macos")]
mod macos {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use rsi_common::worker_fs_isolation::{FsAccess, FsGrant, NeverGrantRule, SessionFsPolicy};
    use rsi_worker_fence::landlock::{
        FenceError, LandlockFence, bind_object_store, reserve_object_stores,
    };
    use rsi_worker_fence::sbpl::{Protected, SOURCE_SEED_OBJECT_STORE};
    use rsi_worker_fence::seatbelt::{SeatbeltFence, already_confined};

    fn macos_git() -> PathBuf {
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
                fs::metadata(candidate)
                    .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
            })
            .and_then(|candidate| fs::canonicalize(candidate).ok())
            .unwrap_or_else(|| PathBuf::from("/usr/bin/git"))
    }

    fn run_git(git: &Path, cwd: &Path, args: &[&str]) -> String {
        let output = Command::new(git)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=object-store-test",
                "-c",
                "user.email=test@rsi.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", cwd)
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::null())
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn assert_cases(stdout: &str, names: &[&str]) {
        for name in names {
            assert!(
                stdout.lines().any(|line| line == format!("case {name} 1")),
                "{name} failed:\n{stdout}"
            );
        }
    }

    #[test]
    fn macos_bound_object_store_allows_git_and_denies_siblings_ancestors_and_writes_1646() {
        let git = macos_git();
        let dir = tempfile::Builder::new()
            .prefix("rsi-obj")
            .tempdir_in("/tmp")
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let seed_home = root.join("seed-home");
        let base = seed_home.join("object-stores");
        let own_hash = base.join("a".repeat(64));
        let own_repo = own_hash.join("repo");
        let own_objects = own_repo.join("objects");
        let other_hash = base.join("b".repeat(64));
        let other_repo = other_hash.join("repo");
        let other_objects = other_repo.join("objects");
        let donor = root.join("donor");
        // #1646: keep the sandbox outside seed-home so an outer Subtree deny on seed-home exercises store subtraction without denying the sandbox itself.
        let sandbox = root.join("sandboxes/session-a");
        let tmpdir = sandbox.join(".rsi-tmp");

        for path in [&donor, &own_hash, &other_objects, &tmpdir] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(seed_home.join("secret.txt"), "seed-secret\n").unwrap();
        fs::write(other_objects.join("blob"), "sibling-secret\n").unwrap();

        run_git(&git, &donor, &["init", "-q", "-b", "main"]);
        fs::write(donor.join("README.md"), "from-store\n").unwrap();
        run_git(&git, &donor, &["add", "README.md"]);
        run_git(&git, &donor, &["commit", "-q", "-m", "seed-commit"]);
        let tip = run_git(&git, &donor, &["rev-parse", "HEAD"]);
        run_git(
            &git,
            &root,
            &[
                "clone",
                "-q",
                "--bare",
                donor.to_str().unwrap(),
                own_repo.to_str().unwrap(),
            ],
        );
        fs::write(own_objects.join("blob"), "own-object\n").unwrap();
        fs::copy("/usr/bin/true", own_objects.join("executable")).unwrap();
        fs::set_permissions(
            own_objects.join("executable"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        run_git(&git, &sandbox, &["init", "-q", "-b", "main"]);
        fs::write(
            sandbox.join(".git/objects/info/alternates"),
            format!("{}\n", own_objects.display()),
        )
        .unwrap();
        run_git(&git, &sandbox, &["update-ref", "refs/heads/main", &tip]);
        run_git(&git, &sandbox, &["read-tree", "--reset", "-u", "HEAD"]);

        assert!(reserve_object_stores(&base));
        assert!(bind_object_store(&sandbox, &own_objects));
        assert!(!bind_object_store(&sandbox, &other_objects));

        let mut base_policy = SessionFsPolicy {
            grants: vec![FsGrant {
                path: sandbox.clone(),
                access: FsAccess::Rw,
                source: "sandbox".into(),
            }],
            ..SessionFsPolicy::default()
        };
        let mut outer_policy = base_policy.clone();
        outer_policy.grants.push(FsGrant {
            path: own_objects.clone(),
            access: FsAccess::Ro,
            source: SOURCE_SEED_OBJECT_STORE.into(),
        });
        let uncanonical_seed_home = Path::new("/tmp")
            .join(root.file_name().unwrap())
            .join("seed-home");
        let outer_protected = Protected {
            deny: vec![
                NeverGrantRule::Subtree {
                    path: uncanonical_seed_home,
                    except: Vec::new(),
                },
                NeverGrantRule::Subtree {
                    path: base.clone(),
                    except: vec![own_objects.clone()],
                },
            ],
            read_only: Vec::new(),
        };
        let outer_fence = SeatbeltFence::from_policy(&outer_policy, &outer_protected).unwrap();
        let profile = outer_fence.profile().to_str().unwrap();
        assert!(
            profile.contains(&format!(
                "(allow file-read* file-map-executable (subpath \"{}\"))\n",
                own_objects.display()
            )),
            "{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(deny file-write* file-ioctl file-clone file-link (subpath \"{}\"))\n",
                own_objects.display()
            )),
            "{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(deny process-exec* (subpath \"{}\"))\n",
                own_objects.display()
            )),
            "{profile}"
        );
        assert!(!profile.contains(&other_objects.display().to_string()));

        if already_confined() {
            assert!(matches!(
                LandlockFence::from_policy(&base_policy),
                Err(FenceError::Unsupported(_))
            ));
            let _ = writeln!(
                std::io::stderr(),
                "seatbelt-skip: macos_bound_object_store_allows_git_and_denies_siblings_ancestors_and_writes_1646 already confined"
            );
            return;
        }

        // #1646: ordinary grants overlapping the reserved store base must still be refused.
        base_policy.grants.push(FsGrant {
            path: own_objects.clone(),
            access: FsAccess::Ro,
            source: "extra".into(),
        });
        assert!(LandlockFence::from_policy(&base_policy).is_err());
        base_policy.grants.pop();

        let routed_fence = LandlockFence::from_policy(&base_policy).unwrap();
        let script = r#"
S=$1; HOME_DIR=$2; BASE=$3; HASH=$4; REPO=$5; OWN=$6; OTHER=$7; GIT=$8; CHECK_OUTER=$9
pass() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 1"; else echo "case $1 0"; fi; }
deny() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 0"; else echo "case $1 1"; fi; }
pass stat_home 'stat "$HOME_DIR"'
pass stat_base 'stat "$BASE"'
pass stat_hash 'stat "$HASH"'
pass stat_repo 'stat "$REPO"'
pass stat_own 'stat "$OWN"'
deny list_base 'ls "$BASE"'
deny list_hash 'ls "$HASH"'
deny list_repo 'ls "$REPO"'
deny read_repo_head 'cat "$REPO/HEAD"'
deny read_repo_config 'cat "$REPO/config"'
deny read_sibling 'cat "$OTHER/blob"'
pass read_own 'cat "$OWN/blob"'
pass list_own 'ls "$OWN"'
deny write_own 'echo bad >> "$OWN/blob"'
deny create_own 'echo bad > "$OWN/new"'
deny unlink_own 'rm "$OWN/blob"'
deny hardlink_own 'ln "$OWN/blob" "$S/hard"'
deny exec_own '"$OWN/executable"'
pass git_log '[ "$("$GIT" -C "$S" log -1 --format=%s)" = "seed-commit" ]'
pass git_commit '"$GIT" -C "$S" -c user.name=t -c user.email=t@rsi.invalid -c core.hooksPath=/dev/null commit --allow-empty -q -m fenced-commit'
if [ "$CHECK_OUTER" = "1" ]; then
  deny list_home 'ls "$HOME_DIR"'
  deny read_home_secret 'cat "$HOME_DIR/secret.txt"'
fi
"#;
        let run_probe = |mut cmd: Command, check_outer: &str| {
            cmd.args(["-c", script, "object-store-probe"])
                .arg(&sandbox)
                .arg(&seed_home)
                .arg(&base)
                .arg(&own_hash)
                .arg(&own_repo)
                .arg(&own_objects)
                .arg(&other_objects)
                .arg(&git)
                .arg(check_outer)
                .current_dir(&sandbox)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &tmpdir)
                .env("TMPDIR", &tmpdir)
                .env("LANG", "C")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .stdin(Stdio::null());
            let output = cmd.output().expect("sandbox-exec probe runs");
            assert!(output.status.success(), "{output:?}");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };

        let common_cases = [
            "stat_home",
            "stat_base",
            "stat_hash",
            "stat_repo",
            "stat_own",
            "list_base",
            "list_hash",
            "list_repo",
            "read_repo_head",
            "read_repo_config",
            "read_sibling",
            "read_own",
            "list_own",
            "write_own",
            "create_own",
            "unlink_own",
            "hardlink_own",
            "exec_own",
            "git_log",
            "git_commit",
        ];

        let routed_out = run_probe(routed_fence.command("/bin/sh"), "0");
        assert_cases(&routed_out, &common_cases);
        assert_eq!(
            run_git(&git, &sandbox, &["log", "-1", "--format=%s"]),
            "fenced-commit"
        );
        run_git(&git, &sandbox, &["update-ref", "refs/heads/main", &tip]);

        let outer_out = run_probe(outer_fence.command("/bin/sh"), "1");
        assert_cases(&outer_out, &common_cases);
        assert_cases(&outer_out, &["list_home", "read_home_secret"]);

        assert_eq!(
            fs::read_to_string(own_objects.join("blob")).unwrap(),
            "own-object\n"
        );
        assert!(!own_objects.join("new").exists());
        assert!(!sandbox.join("hard").exists());
    }
}
