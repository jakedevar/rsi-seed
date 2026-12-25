use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// #9525: [`fallback`] runs git in a worker's sandbox, whose configuration
/// the worker writes, from the daemon's own process and outside the worker
/// fence. A daemon that confines its own git installs a hook here, once; it
/// is called on each of those commands after everything else is set (the
/// directory and the whole environment), so it can confine the child to what
/// that one question needs. With no hook the command runs as before.
static DAEMON_GIT_HOOK: std::sync::OnceLock<fn(&mut Command)> = std::sync::OnceLock::new();

/// Install the hook. `false` when one is already installed.
pub fn install_daemon_git_hook(hook: fn(&mut Command)) -> bool {
    DAEMON_GIT_HOOK.set(hook).is_ok()
}

/// How long all the questions of one [`fallback`] call may take together.
const QUESTION_BOUND: Duration = Duration::from_secs(5);

/// The exit code of `command`, or `None` when it did not start, was killed
/// by a signal, or was still running at `deadline` (it is then killed and
/// reaped). The caller reads `None` as "an identity may be configured": no
/// fallback is added.
fn exit_code_within(command: &mut Command, deadline: Instant) -> Option<i32> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut child = command.spawn().ok()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

pub fn fallback(
    cwd: &Path,
    session: Uuid,
    environment: &[(OsString, OsString)],
) -> Vec<(OsString, OsString)> {
    let has = |key: &str| environment.iter().any(|(k, _)| k == OsStr::new(key));
    // One bound for the whole question (review da6d4b66 of #9525): the
    // caller holds the daemon's spawn gate, and the configuration read here
    // is the worker's to write (an include that names a FIFO never ends).
    let deadline = Instant::now() + QUESTION_BOUND;
    let missing = |key: &str| {
        let mut command = Command::new("git");
        command
            .args(["config", "--get", key])
            .current_dir(cwd)
            .env_clear()
            .envs(environment.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(hook) = DAEMON_GIT_HOOK.get() {
            hook(&mut command);
        }
        exit_code_within(&mut command, deadline) == Some(1)
    };
    let short = &session.to_string()[..8];
    let mut result = Vec::new();
    for (config, author, committer, value) in [
        (
            "user.name",
            "GIT_AUTHOR_NAME",
            "GIT_COMMITTER_NAME",
            format!("rsi worker {short}"),
        ),
        (
            "user.email",
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_EMAIL",
            format!("seed-worker-{short}@rsi.invalid"),
        ),
    ] {
        if missing(config) && !(config == "user.email" && has("EMAIL")) {
            let suffix = if config == "user.name" {
                "name"
            } else {
                "email"
            };
            for (key, role) in [(author, "author"), (committer, "committer")] {
                if !has(key) && missing(&format!("{role}.{suffix}")) {
                    result.push((key.into(), value.clone().into()));
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(configured: bool) {
        let dir = tempfile::tempdir().unwrap();
        let env: Vec<(OsString, OsString)> = vec![
            (
                "PATH".into(),
                rsi_common::identity::env_var_os("PATH").unwrap(),
            ),
            ("HOME".into(), dir.path().as_os_str().into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ];
        let git = |args: &[&str], extra: &[(OsString, OsString)]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env_clear()
                .envs(env.iter().chain(extra.iter()).map(|(k, v)| (k, v)))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "-q"], &[]);
        if configured {
            git(&["config", "user.name", "Configured Worker"], &[]);
            git(&["config", "user.email", "configured@example.invalid"], &[]);
        }
        let session = Uuid::parse_str("12345678-0000-4000-8000-000000000000").unwrap();
        let fallback = fallback(dir.path(), session, &env);
        git(&["commit", "--allow-empty", "-q", "-m", "test"], &fallback);
        let identity = git(&["log", "-1", "--format=%an <%ae>|%cn <%ce>"], &[]);
        let expected = if configured {
            "Configured Worker <configured@example.invalid>"
        } else {
            "rsi worker 12345678 <seed-worker-12345678@rsi.invalid>"
        };
        assert_eq!(identity.trim(), format!("{expected}|{expected}"));
    }

    #[test]
    fn missing_identity_commits() {
        commit(false);
    }

    #[test]
    fn configured_identity_commits() {
        commit(true);
    }

    #[test]
    fn existing_environment_components_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let env = vec![
            ("GIT_AUTHOR_NAME".into(), "Existing".into()),
            (
                "GIT_COMMITTER_EMAIL".into(),
                "existing@example.invalid".into(),
            ),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            (
                "GIT_CONFIG_GLOBAL".into(),
                dir.path().join("missing").into_os_string(),
            ),
        ];
        let values = fallback(dir.path(), Uuid::nil(), &env);
        assert!(values.iter().any(|(key, _)| key == "GIT_COMMITTER_NAME"));
        assert!(values.iter().any(|(key, _)| key == "GIT_AUTHOR_EMAIL"));
        assert_eq!(values.len(), 2);
    }

    #[test]
    fn expired_deadline_does_not_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("should-not-exist");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &format!(": > {}", marker.display())]);
        let expired = Instant::now() - Duration::from_secs(1);
        assert_eq!(exit_code_within(&mut command, expired), None);
        assert!(
            !marker.exists(),
            "exit_code_within spawned a child past its deadline"
        );
    }
}
