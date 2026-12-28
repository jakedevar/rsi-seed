//! The macOS Keychain half of the operator's Claude login (hub #9781).
//!
//! The CLI renews into the Keychain and can leave its credentials file behind,
//! so there the login is the newer of the file and the CLI's one item. The
//! daemon only reads it, with Apple's `security`; the secret stays in a pipe
//! and in memory, never in an argument, a log or an error.

use std::io::Read as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::claude_config::{Login, Master, access_only};

/// The CLI's item for its default config directory.
const SERVICE: &str = "Claude Code-credentials";
#[cfg(not(test))]
const PROGRAM: &str = "/usr/bin/security";
/// Unit tests never start the real program.
#[cfg(test)]
const PROGRAM: &str = "/nonexistent/security";
/// Past it `security` is asking a person, or stuck.
const TIMEOUT: Duration = Duration::from_secs(5);
/// `security`'s exit status when there is no such item.
const NOT_FOUND: i32 = 44;

/// The login of `master`, and why its Keychain item could not be used.
///
/// Only the default config directory of the OS user's own home has the item:
/// a daemon under another `HOME` (every test) reads its file alone.
pub(super) fn login(master: &Master) -> (Result<Login, String>, Option<String>) {
    let user = cfg!(target_os = "macos")
        .then(|| {
            nix::unistd::User::from_uid(nix::unistd::getuid())
                .ok()
                .flatten()
        })
        .flatten()
        .filter(|user| master.dir == user.dir.join(".claude"));
    match user {
        Some(user) => login_with(master, Path::new(PROGRAM), &user.name, TIMEOUT),
        None => (master.file_login(), None),
    }
}

/// The generic password of `service` and `account` as `program` prints it,
/// `None` when there is no such item. Any other outcome says why, without
/// anything the program printed.
fn read_item(
    program: &Path,
    service: &str,
    account: &str,
    timeout: Duration,
) -> Result<Option<Vec<u8>>, String> {
    let mut child = Command::new(program)
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("security did not start: {error}"))?;
    let (send, output) = mpsc::channel();
    if let Some(mut stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = stdout.read_to_end(&mut bytes).map(|_| bytes);
            let _ = send.send(read);
        });
    }
    let end = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("security did not answer within {timeout:?}"));
            }
        }
    };
    match status.code() {
        Some(0) => match output.recv_timeout(Duration::from_secs(1)) {
            Ok(Ok(bytes)) => Ok(Some(bytes)),
            _ => Err("security's answer could not be read".into()),
        },
        Some(NOT_FOUND) => Ok(None),
        Some(code) => Err(format!("security was refused (exit status {code})")),
        None => Err("security was stopped by a signal".into()),
    }
}

/// The newer of `master`'s file and the `account` item `program` reads, by the
/// expiry inside. The second value says why the item could not be used.
fn login_with(
    master: &Master,
    program: &Path,
    account: &str,
    timeout: Duration,
) -> (Result<Login, String>, Option<String>) {
    let file = master.file_login();
    let item = read_item(program, SERVICE, account, timeout).and_then(|bytes| {
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        // The parser's own errors name the file, so they are not passed on.
        match access_only(Some(&bytes)) {
            Ok(login @ Login::Access { .. }) => Ok(Some(login)),
            _ if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() => {
                Err("its content is not JSON".into())
            }
            _ => Err("it holds no Claude login".into()),
        }
    });
    let expiry = |login: &Login| match login {
        Login::Access { expires_at_ms, .. } => Some(*expires_at_ms),
        _ => None,
    };
    match item {
        Ok(Some(item)) if file.as_ref().ok().and_then(expiry) < expiry(&item) => (Ok(item), None),
        Ok(_) => (file, None),
        Err(why) => (
            file,
            Some(format!(
                "the Keychain item \"{SERVICE}\" could not be used: {why}; unlock the login keychain and allow /usr/bin/security to read it, or log in with claude"
            )),
        ),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    const LATER: i64 = 4_102_444_800_000;

    fn login(access: &str, expires_at_ms: i64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"decoy","expiresAt":{expires_at_ms}}}}}"#
        )
    }

    /// A stand-in `security` that answers only the reader's exact arguments
    /// for the account `operator`, and `body` then.
    fn security(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("security");
        let script = format!(
            "#!/bin/sh\n[ \"$*\" = \"find-generic-password -s Claude Code-credentials -a operator -w\" ] || exit 44\n{body}\n"
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn item(text: &str) -> String {
        format!("printf '%s\\n' '{text}'")
    }

    fn read(file: Option<&str>, body: &str, account: &str) -> (String, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let master = Master::resolve(dir.path(), None);
        std::fs::create_dir_all(&master.dir).unwrap();
        if let Some(file) = file {
            std::fs::write(master.dir.join(".credentials.json"), file).unwrap();
        }
        let program = security(dir.path(), body);
        let (login, note) = login_with(&master, &program, account, Duration::from_secs(2));
        let held = match login {
            Ok(Login::Access { bytes, .. }) => String::from_utf8(bytes).unwrap(),
            other => format!("{other:?}"),
        };
        assert!(!held.contains("decoy"), "a refresh token was kept");
        (held, note)
    }

    #[test]
    fn the_newer_of_the_file_and_the_item_counts() {
        let old = login("file-access", 1_000);
        let new = item(&login("item-access", LATER));
        assert!(read(Some(&old), &new, "operator").0.contains("item-access"));
        assert!(read(None, &new, "operator").0.contains("item-access"));
        assert!(
            read(Some("not json"), &new, "operator")
                .0
                .contains("item-access")
        );
        let newer = login("file-access", LATER);
        let older = item(&login("item-access", 1_000));
        assert!(
            read(Some(&newer), &older, "operator")
                .0
                .contains("file-access")
        );
    }

    #[test]
    fn an_item_of_another_account_is_not_read() {
        let old = login("file-access", 1_000);
        let new = item(&login("item-access", LATER));
        let (held, note) = read(Some(&old), &new, "someone-else");
        assert!(held.contains("file-access"), "{held}");
        assert_eq!(note, None, "no item is not a fault");
    }

    #[test]
    fn a_refusal_a_time_out_or_broken_content_leaves_the_file_and_says_why() {
        let old = login("file-access", 1_000);
        for (body, why) in [
            ("exit 36", "exit status 36"),
            ("exec sleep 30", "did not answer"),
            ("echo 'secret-but-not-a-login'", "not JSON"),
            ("echo '{}'", "no Claude login"),
        ] {
            let (held, note) = read(Some(&old), body, "operator");
            assert!(held.contains("file-access"), "{body}: {held}");
            let note = note.unwrap_or_default();
            assert!(note.contains(why), "{body}: {note}");
            assert!(!note.contains("secret-but"), "{note}");
        }
    }
}
