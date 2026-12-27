//! #361: run the Python-free repository guards (`seed-repo-guard`) as a bounded
//! child process.
//!
//! The lander and the queue probe used to start `python3
//! tools/check-released-migrations.py` and `tools/rolling-migration-renumber.py`.
//! Their replacements are guards of the `rsi-repo-guards` crate, run through its
//! `seed-repo-guard` executable: `<exe> <guard> <args...>`.
//!
//! This crate does NOT link `rsi-repo-guards`. That crate enables
//! `serde_json/preserve_order`, and Cargo unifies a dependency's features across
//! one build: linking it would reorder every `serde_json::Map` in the daemon,
//! the lander and their tests and move the canonical digests and stored JSON
//! that depend on sorted keys (the bundled starter digests changed). The guard
//! stays a separate executable built in its own invocation.
//!
//! Trust: the executable is never a file of the repository or of a candidate.
//! [`trusted_tool`] answers for a repository and the `target` commit the guard
//! judges against with the `seed-repo-guard` installed beside the running daemon
//! or lander binary; none installed means no guard can run and a caller must
//! not guess (fail closed). An identity record beside the executable
//! (`<exe>.identity.json`, [`check_identity`]) binds its digest and the complete
//! tree it was built from: when one exists the tool is trusted only for a target
//! with that tree, and any mismatch refuses. Hub #3621's materializer writes the
//! record and replaces [`trusted_tool`]'s answer, not its callers. The installer
//! and a deploy write an installed-scope record beside the guard they install
//! (#918, [`INSTALLED_SCOPE`]): it binds the installed bytes for every target.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The guard executable's file name (beside the daemon and lander binaries).
pub const GUARD_BIN: &str = "seed-repo-guard";
/// The most stdout or stderr one guard run may return; more is a failed run.
pub const MAX_GUARD_OUTPUT: u64 = 8 << 20;

/// What one guard run did.
#[derive(Debug)]
pub enum GuardRun {
    /// It exited with `code`; `stderr` is lossy UTF-8.
    Exited {
        code: i32,
        stdout: Vec<u8>,
        stderr: String,
    },
    /// The deadline passed; the child's process group was killed and reaped.
    TimedOut,
    /// It could not run: the executable would not start, was killed by a
    /// signal, or answered more than [`MAX_GUARD_OUTPUT`].
    Failed(String),
}

impl GuardRun {
    /// Exit code 0.
    #[must_use]
    pub const fn success(&self) -> bool {
        matches!(self, Self::Exited { code: 0, .. })
    }

    /// The text a refusal carries: stderr of an exited run, else the reason it
    /// did not finish.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Exited { stderr, .. } => stderr.trim().to_owned(),
            Self::TimedOut => "the guard did not finish before its deadline".to_owned(),
            Self::Failed(reason) => reason.clone(),
        }
    }

    /// The text a source-guard refusal carries: both streams of an exited run
    /// (source guards print their findings to stdout, which [`Self::reason`]
    /// leaves out) after its exit code, else the reason it did not finish.
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::Exited {
                code,
                stdout,
                stderr,
            } => format!("exit {code}: {}{stderr}", String::from_utf8_lossy(stdout)),
            _ => self.reason(),
        }
    }
}

#[cfg(any(test, feature = "test-seam"))]
static TEST_TOOLS: std::sync::Mutex<Vec<(PathBuf, PathBuf)>> = std::sync::Mutex::new(Vec::new());

/// Test seam: answer [`trusted_tool`] for `repo` (compared by canonical path).
#[cfg(any(test, feature = "test-seam"))]
pub fn register_test_tool(repo: &Path, exe: PathBuf) {
    let key = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut tools = TEST_TOOLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tools.retain(|(path, _)| path != &key);
    tools.push((key, exe));
}

/// The suffix of the identity record a materializer writes beside a guard it
/// built for one target: `<exe>.identity.json`.
pub const IDENTITY_SUFFIX: &str = ".identity.json";

/// The `scope` of a record the installer or a deploy writes beside the guard it
/// installs (#918, hub #6280).
pub const INSTALLED_SCOPE: &str = "installed";

/// What an executable's identity record says about it (#361, hub #3621).
#[derive(Debug, PartialEq, Eq)]
pub enum Identity {
    /// No record: only the interim installed-beside-the-binary trust applies.
    Absent,
    /// The record matches the binary and, when asked, the target's tree.
    Verified,
    /// A record exists and does not authenticate this executable for this use.
    Refused(String),
}

/// The record's path for `exe`.
#[must_use]
pub fn identity_path(exe: &Path) -> PathBuf {
    let mut path = exe.as_os_str().to_owned();
    path.push(IDENTITY_SUFFIX);
    PathBuf::from(path)
}

fn is_hex(text: &str, lengths: &[usize]) -> bool {
    lengths.contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A parsed identity record (schema 1).
struct Record {
    /// The commit the guard was built from (the deploy SHA for an installed one).
    commit: String,
    tree: String,
    digest: String,
    /// `scope: "installed"` (#918): written by the installer or a deploy beside
    /// the guard it installs. Its tree is provenance, not a binding to one target.
    installed: bool,
}

/// Parse `{"schema":1,"commit","tree","binary_sha256"[,"scope":"installed"]}`.
/// Any other shape, an unknown scope included, is an error: never a weaker record.
fn parse_record(text: &str) -> Result<Record, String> {
    let record: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| format!("identity record is not JSON: {error}"))?;
    let field = |name: &str| record[name].as_str().unwrap_or_default().to_owned();
    let (commit, tree, digest) = (field("commit"), field("tree"), field("binary_sha256"));
    let installed = record["scope"] == INSTALLED_SCOPE;
    if record["schema"] != 1
        || !(installed || record["scope"].is_null())
        || !is_hex(&commit, &[40, 64])
        || !is_hex(&tree, &[40, 64])
        || !is_hex(&digest, &[64])
    {
        return Err("identity record is malformed".to_owned());
    }
    Ok(Record {
        commit,
        tree,
        digest,
        installed,
    })
}

/// Check `exe` against its identity record `{"schema":1,"commit","tree",
/// "binary_sha256"}`: the digest must be the executable's own, and, when
/// `target_tree` is given, the record's `tree` (the complete tree the guard was
/// built from, which binds every input blob) must be the target commit's tree.
/// An installed-scope record (`"scope":"installed"`, #918) binds the digest
/// only: an installed guard judges every target. A record that exists but
/// cannot be read, parsed or matched is [`Identity::Refused`]: an authenticated
/// tool never degrades to an unauthenticated one.
#[must_use]
pub fn check_identity(exe: &Path, target_tree: Option<&str>) -> Identity {
    use sha2::{Digest, Sha256};
    let text = match std::fs::read_to_string(identity_path(exe)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Identity::Absent,
        Err(error) => return Identity::Refused(format!("identity record unreadable: {error}")),
    };
    let record = match parse_record(&text) {
        Ok(record) => record,
        Err(reason) => return Identity::Refused(reason),
    };
    let mut hasher = Sha256::new();
    let hashed = std::fs::File::open(exe).and_then(|mut file| {
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            match std::io::Read::read(&mut file, &mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => hasher.update(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    });
    if let Err(error) = hashed {
        return Identity::Refused(format!("cannot read the executable: {error}"));
    }
    if hex::encode(hasher.finalize()) != record.digest {
        return Identity::Refused("the executable does not match its recorded digest".to_owned());
    }
    match target_tree {
        Some(target) if !record.installed && target != record.tree => Identity::Refused(format!(
            "built from tree {}, not the target's tree {target}",
            record.tree
        )),
        _ => Identity::Verified,
    }
}

/// Whether `exe`'s record is a readable installed-scope record (#918).
fn has_installed_record(exe: &Path) -> bool {
    std::fs::read_to_string(identity_path(exe))
        .ok()
        .and_then(|text| parse_record(&text).ok())
        .is_some_and(|record| record.installed)
}

/// The tree object id of `commit` in `repo`, read with plain git.
#[must_use]
pub fn tree_of(repo: &Path, commit: &str) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{commit}^{{tree}}"),
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && is_hex(text.trim(), &[40, 64])).then(|| text.trim().to_owned())
}

/// `exe` if it may judge work on `target` in `repo`. With no identity record
/// (the interim installed tool) it is trusted as installed; with one it must
/// authenticate for the target's tree, and a target that has no readable tree
/// is refused rather than guessed. An installed-scope record (#918) binds the
/// installed bytes only, for every target, like the interim trust it hardens.
fn authenticated(exe: PathBuf, repo: &Path, target: &str) -> Option<PathBuf> {
    if !identity_path(&exe).exists() {
        return Some(exe);
    }
    if has_installed_record(&exe) {
        return (check_identity(&exe, None) == Identity::Verified).then_some(exe);
    }
    let tree = tree_of(repo, target)?;
    (check_identity(&exe, Some(&tree)) == Identity::Verified).then_some(exe)
}

/// The executable that runs the guards for work on `repo` judged against
/// `target` (a commit of `repo`), if one is trusted. The target is what hub
/// #3621's materializer builds the guard for: it replaces this answer, not its
/// callers.
#[must_use]
pub fn trusted_tool(repo: &Path, target: &str) -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-seam"))]
    {
        let _ = target;
        let key = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
        let tools = TEST_TOOLS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return tools
            .iter()
            .find(|(path, _)| path == &key)
            .map(|(_, exe)| exe.clone());
    }
    #[cfg(not(any(test, feature = "test-seam")))]
    {
        authenticated(installed_tool()?, repo, target)
    }
}

/// The `REV=PATH` value of `rsi_repo_guards::scoped_runner::lander_guard::ENV`
/// (#6878): the guard [`trusted_tool`] answers for `repo` and `target`, the one
/// the lander judges static guards with, and the commit its identity record
/// names (`unrecorded` under the interim trust that has no record).
#[must_use]
pub fn lander_guard_env(repo: &Path, target: &str) -> Option<String> {
    let exe = trusted_tool(repo, target)?;
    let commit = std::fs::read_to_string(identity_path(&exe))
        .ok()
        .and_then(|text| parse_record(&text).ok())
        .map_or_else(|| "unrecorded".to_owned(), |record| record.commit);
    Some(format!("{commit}={}", exe.display()))
}

/// The `seed-repo-guard` installed beside the running executable.
#[must_use]
pub fn installed_tool() -> Option<PathBuf> {
    installed_tool_in(std::env::current_exe().ok()?.parent()?).ok()
}

/// Installed-tool lookup failures. A missing guard and an untrusted location
/// are distinct, named refusals; deploy preserves these in its failure reason.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum InstalledToolError {
    #[error("guard_home_unresolvable: cannot resolve the operator's home directory")]
    HomeUnresolvable,
    #[error("guard_unresolvable: cannot resolve a regular installed file at {}", .0.display())]
    Unresolvable(PathBuf),
    #[error("guard_untrusted_path: {} is outside the operator install locations", .0.display())]
    UntrustedPath(PathBuf),
}

/// The `seed-repo-guard` installed in `dir`, the directory of a daemon or lander
/// binary: what [`installed_tool`] answers for a binary that runs from `dir`. A
/// deploy asks this of the install directory of the build it is putting live
/// (hub #3886), so its verdict and the running binary's cannot differ.
///
/// Only the exact canonical guard paths in `~/.rsi-seed/install` and `~/.local/bin`
/// qualify (#3911). This permits the hub's transitional hand symlink between
/// those directories, but never a sandbox/target/PATH executable. The allowed
/// directories themselves are NOT canonicalized into new trust roots: a
/// redirected install directory must fail closed too. No identity record can
/// grant an executable outside these locations installed-tool trust.
///
/// # Errors
/// A named [`InstalledToolError`] when the location is untrusted or missing.
#[must_use]
pub fn installed_tool_in(dir: &Path) -> Result<PathBuf, InstalledToolError> {
    let home = dirs::home_dir().ok_or(InstalledToolError::HomeUnresolvable)?;
    installed_tool_in_home(dir, &home)
}

/// Validate the directory even when staging will replace the guard itself.
/// Resolve the home anchor (e.g. macOS `/var` -> `/private/var`), but require
/// the install directories below it to retain their exact protected paths.
pub fn installed_guard_dir_in_home(dir: &Path, home: &Path) -> Result<PathBuf, InstalledToolError> {
    let home = home
        .canonicalize()
        .map_err(|_| InstalledToolError::HomeUnresolvable)?;
    let resolved = dir
        .canonicalize()
        .map_err(|_| InstalledToolError::Unresolvable(dir.to_path_buf()))?;
    if resolved
        != rsi_common::identity::default_home_of(&home).join(rsi_common::identity::INSTALL_DIR_NAME)
        && resolved != home.join(".local/bin")
    {
        return Err(InstalledToolError::UntrustedPath(resolved));
    }
    Ok(resolved)
}

/// Explicit home anchor for hermetic deploy/lookup fixtures; production uses
/// the daemon's home, never the deploy source, target or requested install dir.
pub fn installed_tool_in_home(dir: &Path, home: &Path) -> Result<PathBuf, InstalledToolError> {
    installed_guard_dir_in_home(dir, home)?;
    let sibling = dir.join(format!("{GUARD_BIN}{}", std::env::consts::EXE_SUFFIX));
    let resolved = sibling
        .canonicalize()
        .map_err(|_| InstalledToolError::Unresolvable(sibling.clone()))?;
    installed_guard_dir_in_home(
        resolved
            .parent()
            .ok_or_else(|| InstalledToolError::UntrustedPath(resolved.clone()))?,
        home,
    )?;
    if resolved.file_name() != sibling.file_name() {
        return Err(InstalledToolError::UntrustedPath(resolved));
    }
    if !resolved.is_file() {
        return Err(InstalledToolError::Unresolvable(resolved));
    }
    // Identity is optional, but an agent-writable record must not authenticate
    // the operator's binary for a tree selected by the agent.
    let record = identity_path(&resolved);
    match record.canonicalize() {
        Ok(path) if path == record => {}
        Ok(path) => return Err(InstalledToolError::UntrustedPath(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(&record).is_ok() {
                return Err(InstalledToolError::Unresolvable(record));
            }
        }
        Err(_) => return Err(InstalledToolError::Unresolvable(record)),
    }
    Ok(resolved)
}

/// Run `<exe> <guard> <args...>` in `cwd` with exactly the environment `env`,
/// until it exits or `timeout` passes. On a timeout the child's whole process
/// group is killed and reaped. Output is bounded by [`MAX_GUARD_OUTPUT`].
/// Floor calls always use the versioned argument-file protocol (#5855), so an
/// old guard refuses before tests at the planned floor. Other calls spill at
/// 8 KiB, below single-argument and aggregate command-line limits on all hosts.
/// The private file retains every argument and is removed after the child exits.
#[must_use]
pub fn run_guard(
    exe: &Path,
    guard: &str,
    args: &[&str],
    cwd: &Path,
    env: impl IntoIterator<Item = (OsString, OsString)>,
    timeout: Duration,
) -> GuardRun {
    let use_file = matches!(guard, "landing-zero-floor" | "landing-executed-floor")
        || args.iter().fold(guard.len(), |size, arg| {
            size.saturating_add(arg.len()).saturating_add(1)
        }) >= 8 * 1024;
    let payload = if use_file {
        let file = tempfile::NamedTempFile::new().and_then(|mut file| {
            serde_json::to_writer(file.as_file_mut(), &(guard, args))
                .map_err(std::io::Error::other)?;
            // Close before the guard reopens it (also on Windows).
            Ok(file.into_temp_path())
        });
        match file {
            Ok(file) => Some(file),
            Err(error) => {
                return GuardRun::Failed(format!("cannot write guard argument file: {error}"));
            }
        }
    } else {
        None
    };
    let mut command = Command::new(exe);
    if let Some(file) = &payload {
        command.arg("--args-file-v1").arg(file.as_os_str());
    } else {
        command.arg(guard).args(args);
    }
    command
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return GuardRun::Failed(format!("cannot start {}: {error}", exe.display())),
    };
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => break None,
        }
    };
    if status.is_none() {
        kill_group(&mut child);
    }
    let (stdout, stderr) = (
        stdout.join().unwrap_or_default(),
        stderr.join().unwrap_or_default(),
    );
    let Some(status) = status else {
        return GuardRun::TimedOut;
    };
    if stdout.len() as u64 > MAX_GUARD_OUTPUT || stderr.len() as u64 > MAX_GUARD_OUTPUT {
        return GuardRun::Failed("the guard printed more than the output bound".to_owned());
    }
    match status.code() {
        Some(code) => GuardRun::Exited {
            code,
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        },
        None => GuardRun::Failed(format!("the guard was killed by a signal ({status})")),
    }
}

/// Read at most the output bound from `pipe` on its own thread.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            let _ = pipe.take(MAX_GUARD_OUTPUT + 1).read_to_end(&mut bytes);
        }
        bytes
    })
}

#[cfg(unix)]
fn kill_group(child: &mut std::process::Child) {
    // SAFETY: `kill` takes a pid and a signal; the group id is the child's pid
    // because it was started with `process_group(0)`.
    unsafe {
        nix::libc::kill(-(child.id() as i32), nix::libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn kill_group(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The arguments of the `landing-zero-floor` guard (#5635 slice 2): the diff
/// bounds, the changed packages and deduplicated test-coverage facts as
/// `[[program, [arg...]], ...]` JSON. The guard reads the diff paths itself.
/// Only the first subcommand, `-p` identities and the legacy shard script
/// affect its verdict. Strip filters and unrelated arguments before spawning:
/// the payload grows with changed packages, never filter size or command count
/// (#5660). This preserves coverage, not the receipt's redundant command count.
pub fn zero_floor_args<'a>(
    base: &str,
    head: &str,
    packages: &[String],
    tests: impl Iterator<Item = (&'a str, &'a [String])>,
) -> Vec<String> {
    let packages_set: std::collections::BTreeSet<_> = packages.iter().map(String::as_str).collect();
    let mut coverage = std::collections::BTreeSet::new();
    for (program, args) in tests {
        if program == "scripts/run-rsid-test-shards.sh"
            && packages_set
                .iter()
                .any(|p| matches!(*p, "rsid" | "rsid-store"))
        {
            coverage.insert((program.to_owned(), Vec::new()));
        }
        if let Some(subcommand) = args
            .first()
            .filter(|a| matches!(a.as_str(), "test" | "nextest"))
        {
            for pair in args.windows(2) {
                if pair[0] == "-p" && packages_set.contains(pair[1].as_str()) {
                    coverage.insert((
                        "cargo".to_owned(),
                        vec![subcommand.clone(), "-p".into(), pair[1].clone()],
                    ));
                }
            }
        }
    }
    vec![
        base.into(),
        head.into(),
        packages.join(","),
        serde_json::to_string(&coverage).expect("coverage facts serialize"),
    ]
}

/// The receipt line of a satisfied floor, or the refusal text: the guard's own
/// typed `changed_package_zero_tests` message, else why the guard did not run
/// (no trusted guard installed, a deadline, a failed start), which fails closed.
pub fn zero_floor_verdict(run: &GuardRun) -> Result<String, String> {
    match run {
        GuardRun::Exited {
            code: 0, stdout, ..
        } => Ok(String::from_utf8_lossy(stdout).trim().to_owned()),
        GuardRun::Exited { code: 1, .. } => Err(run.reason()),
        _ => Err(format!("landing_zero_floor_unavailable: {}", run.reason())),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A source guard's refusal keeps its stdout findings and stderr (#5398).
    #[test]
    fn detail_keeps_both_streams_of_an_exited_run() {
        let run = GuardRun::Exited {
            code: 1,
            stdout: b"a.rs:1: finding\n".to_vec(),
            stderr: "note\n".into(),
        };
        assert_eq!(run.detail(), "exit 1: a.rs:1: finding\nnote\n");
        assert_eq!(GuardRun::Failed("why".into()).detail(), "why");
    }

    /// #6878: the scoped runner is named the lander's guard with the commit its
    /// identity record names, or `unrecorded` when it has none.
    #[test]
    fn lander_guard_env_names_the_trusted_guard_and_its_recorded_commit() {
        let repo = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let exe = script(tools.path(), "exit 0");
        register_test_tool(repo.path(), exe.clone());
        assert_eq!(
            lander_guard_env(repo.path(), "origin/rolling").unwrap(),
            format!("unrecorded={}", exe.display())
        );
        let commit = "3971b3663d69890ab6c4d96a4c93b9c56f5bc0ab";
        let record = installed_identity_record(commit, commit, &"a".repeat(64));
        std::fs::write(identity_path(&exe), record).unwrap();
        assert_eq!(
            lander_guard_env(repo.path(), "origin/rolling").unwrap(),
            format!("{commit}={}", exe.display())
        );
    }

    fn script(dir: &Path, body: &str) -> PathBuf {
        let exe = dir.join("seed-repo-guard");
        std::fs::write(&exe, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        exe
    }

    fn env() -> Vec<(OsString, OsString)> {
        vec![(
            "PATH".into(),
            rsi_common::identity::env_var_os("PATH").unwrap_or_default(),
        )]
    }

    // Exercise the lander's actual file encoder and process spawn without
    // Cargo. The child returns exactly what it received, including the path
    // so the parent can check cleanup. The guard crate tests the verdicts.
    fn file_reaches_guard(guard: &str, args: &[String]) {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(
            dir.path(),
            r#"test "$#" -eq 2 || exit 2
test "$1" = --args-file-v1 || exit 2
printf '%s\n' "$2"
cat "$2""#,
        );
        let refs: Vec<_> = args.iter().map(String::as_str).collect();
        let run = run_guard(
            &exe,
            guard,
            &refs,
            dir.path(),
            env(),
            Duration::from_secs(10),
        );
        let GuardRun::Exited {
            code: 0, stdout, ..
        } = run
        else {
            panic!("{run:?}");
        };
        let split = stdout.iter().position(|byte| *byte == b'\n').unwrap();
        let path = std::str::from_utf8(&stdout[..split]).unwrap();
        assert!(!Path::new(path).exists(), "argument file must be reclaimed");
        let decoded: (String, Vec<String>) = serde_json::from_slice(&stdout[split + 1..]).unwrap();
        assert_eq!(decoded, (guard.to_owned(), args.to_vec()));
    }

    fn zero_floor_reaches_guard(tests: &[(String, Vec<String>)]) {
        let args = zero_floor_args(
            "base",
            "head",
            &["rsid-ops".into()],
            tests.iter().map(|(p, a)| (p.as_str(), a.as_slice())),
        );
        assert_eq!(args[3], r#"[["cargo",["nextest","-p","rsid-ops"]]]"#);
        file_reaches_guard("landing-zero-floor", &args);
    }

    fn nextest(filter: String) -> (String, Vec<String>) {
        (
            "cargo".into(),
            vec![
                "nextest".into(),
                "run".into(),
                "-p".into(),
                "rsid-ops".into(),
                "-E".into(),
                filter,
            ],
        )
    }

    #[test]
    fn zero_floor_spawns_with_a_filter_larger_than_the_single_argument_limit() {
        let expression = (0..12_000)
            .map(|n| format!("test(=module::test_{n})"))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(expression.len() > 128 * 1024);
        zero_floor_reaches_guard(&[nextest(expression)]);
    }

    #[test]
    fn zero_floor_spawns_with_an_aggregate_of_many_individually_small_commands() {
        let tests: Vec<_> = (0..4096)
            .map(|n| nextest(format!("test(=module::individual_test_{n})")))
            .collect();
        assert!(
            tests
                .iter()
                .all(|(_, args)| args.iter().map(String::len).sum::<usize>() < 1024)
        );
        assert!(serde_json::to_vec(&tests).unwrap().len() > 128 * 1024);
        zero_floor_reaches_guard(&tests);
    }

    #[test]
    fn zero_floor_spawns_with_a_normal_bounded_selection() {
        zero_floor_reaches_guard(&[nextest("test(=module::one_test)".into())]);
    }

    #[test]
    fn executed_floor_spawns_with_1748_runs_and_above_the_aggregate_limit() {
        use crate::integration::{GuardCommand, GuardCommandReport, GuardStatus};
        let command = GuardCommand {
            program: "cargo".into(),
            args: vec!["test".into(), "-p".into(), "rsid-ops".into()],
            timeout: Duration::from_secs(1),
        };
        let report = GuardCommandReport {
            program: command.program.clone(),
            args: command.args.clone(),
            status: GuardStatus::Passed,
            stdout_tail: "test result: ok. 1 passed; 0 failed; 0 ignored\n".into(),
            stderr_tail: String::new(),
            output_truncated: false,
            duration: Duration::ZERO,
        };
        let mut record = crate::executed_tests::observe(&command, &report);
        record["source"] = serde_json::json!("a".repeat(40));
        assert!(record.to_string().len() < 1024);
        for (count, limit) in [(1, 0), (1748, 128 * 1024), (20_000, 2 * 1024 * 1024)] {
            let runs = serde_json::to_string(&vec![record.clone(); count]).unwrap();
            assert!(runs.len() > limit, "runs={count} bytes={}", runs.len());
            let args = vec!["base".into(), "head".into(), "rsid-ops".into(), runs];
            file_reaches_guard("landing-executed-floor", &args);
        }
    }

    #[test]
    fn other_guard_calls_spill_single_and_aggregate_arguments_without_losing_data() {
        file_reaches_guard("other-guard", &["x".repeat(128 * 1024)]);
        file_reaches_guard("other-guard", &vec!["x".repeat(1024); 2049]);
    }

    #[test]
    fn an_old_guard_refuses_the_new_floor_transport_before_tests() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), r#"echo "unknown guard '$1'" >&2; exit 2"#);
        let run = run_guard(
            &exe,
            "landing-zero-floor",
            &["base", "head", "rsid-ops", "[]"],
            dir.path(),
            env(),
            Duration::from_secs(10),
        );
        let error = zero_floor_verdict(&run).unwrap_err();
        assert!(error.contains("landing_zero_floor_unavailable"), "{error}");
        assert!(error.contains("unknown guard '--args-file-v1'"), "{error}");
    }

    #[test]
    fn a_guard_run_returns_its_exit_code_stdout_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "echo \"$1 $2\"; echo refused >&2; exit 2");
        let run = run_guard(
            &exe,
            "released-migrations",
            &["a"],
            dir.path(),
            env(),
            Duration::from_secs(10),
        );
        match run {
            GuardRun::Exited {
                code,
                stdout,
                stderr,
            } => {
                assert_eq!(code, 2);
                assert_eq!(stdout, b"released-migrations a\n");
                assert_eq!(stderr.trim(), "refused");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_guard_that_outruns_its_deadline_is_killed_with_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild-survived");
        let exe = script(
            dir.path(),
            &format!("(sleep 3; : > {}) &\nsleep 30", marker.display()),
        );
        let started = Instant::now();
        let run = run_guard(
            &exe,
            "x",
            &[],
            dir.path(),
            env(),
            Duration::from_millis(300),
        );
        assert!(matches!(run, GuardRun::TimedOut), "{run:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(3500));
        assert!(!marker.exists(), "a descendant outlived the kill");
    }

    #[test]
    fn a_missing_executable_is_a_failed_run_not_a_refusal() {
        let run = run_guard(
            Path::new("/nonexistent/seed-repo-guard"),
            "x",
            &[],
            Path::new("/"),
            env(),
            Duration::from_secs(1),
        );
        assert!(matches!(run, GuardRun::Failed(_)), "{run:?}");
    }

    #[test]
    fn the_child_sees_only_the_environment_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "printf '%s' \"${SEED_SESSION_TOKEN:-none}\"");
        let run = run_guard(&exe, "x", &[], dir.path(), env(), Duration::from_secs(10));
        let GuardRun::Exited { stdout, .. } = run else {
            panic!("{run:?}")
        };
        assert_eq!(stdout, b"none");
    }

    /// Whether `pid` names a running process. Linux can briefly retain a killed
    /// orphan as a zombie until its adopter reaps it; that process is already
    /// stopped and cannot outlive the guard deadline.
    fn process_running(pid: &str) -> bool {
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
            stat.is_ok_and(|stat| {
                stat.rsplit_once(") ")
                    .is_some_and(|(_, rest)| !rest.starts_with('Z'))
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Command::new("kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }
    }

    #[test]
    fn a_timed_out_guard_leaves_neither_it_nor_its_descendants_running() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(
            dir.path(),
            "echo $$ > guard.pid\nsleep 300 &\necho $! > child.pid\nwait",
        );
        let run = run_guard(
            &exe,
            "x",
            &[],
            dir.path(),
            env(),
            Duration::from_millis(500),
        );
        assert!(matches!(run, GuardRun::TimedOut), "{run:?}");
        for name in ["guard.pid", "child.pid"] {
            let pid = std::fs::read_to_string(dir.path().join(name)).unwrap();
            let pid = pid.trim();
            // The guard process is waited by run_guard. Descendants are killed
            // as a group; Linux may expose an already-dead orphan as a zombie
            // briefly while its adopting init reaps it.
            let gone = (0..50).any(|_| {
                if process_running(pid) {
                    std::thread::sleep(Duration::from_millis(100));
                    false
                } else {
                    true
                }
            });
            assert!(gone, "{name} ({pid}) outlived the deadline kill");
        }
    }

    #[test]
    fn a_guard_that_prints_more_than_the_output_bound_is_a_failed_run() {
        let dir = tempfile::tempdir().unwrap();
        let more = MAX_GUARD_OUTPUT + (1 << 20);
        for redirect in ["", ">&2"] {
            let exe = script(
                dir.path(),
                &format!("head -c {more} /dev/zero | tr '\\0' x {redirect}"),
            );
            let run = run_guard(&exe, "x", &[], dir.path(), env(), Duration::from_secs(60));
            let GuardRun::Failed(reason) = run else {
                panic!("{redirect:?}: {run:?}")
            };
            assert!(reason.contains("output bound"), "{reason}");
        }
    }

    #[test]
    fn a_guard_output_within_the_bound_is_returned_whole() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "head -c 1048576 /dev/zero | tr '\\0' x");
        let run = run_guard(&exe, "x", &[], dir.path(), env(), Duration::from_secs(60));
        let GuardRun::Exited { code, stdout, .. } = run else {
            panic!("{run:?}")
        };
        assert_eq!((code, stdout.len()), (0, 1 << 20));
    }

    fn record(exe: &Path, tree: &str, digest: &str) {
        std::fs::write(
            identity_path(exe),
            format!(
                "{{\"schema\":1,\"commit\":\"{}\",\"tree\":\"{tree}\",\"binary_sha256\":\"{digest}\"}}",
                "c".repeat(40)
            ),
        )
        .unwrap();
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    }

    #[test]
    fn installed_guard_accepts_operator_files_and_the_transitional_hand_symlink_3911() {
        let dir = crate::test_support::disk_backed_tempdir("guard-operator-layout");
        let home = dir.path().canonicalize().unwrap();
        let install = home.join(".rsi-seed/install");
        let bin = home.join(".local/bin");
        for path in [&install, &bin] {
            std::fs::create_dir_all(path).unwrap();
        }
        let exe = script(&install, "exit 0");
        assert_eq!(installed_tool_in_home(&install, &home), Ok(exe.clone()));
        assert_eq!(check_identity(&exe, None), Identity::Absent);
        std::fs::remove_file(&exe).unwrap();
        let target = script(&bin, "exit 0");
        // The current hub layout, including a relative link, remains trusted.
        std::os::unix::fs::symlink("../../.local/bin/seed-repo-guard", &exe).unwrap();
        assert_eq!(installed_tool_in_home(&install, &home), Ok(target.clone()));
        assert_eq!(installed_tool_in_home(&bin, &home), Ok(target.clone()));
        record(
            &target,
            &"a".repeat(40),
            &sha256_hex(&std::fs::read(&target).unwrap()),
        );
        assert_eq!(installed_tool_in_home(&install, &home), Ok(target.clone()));
        assert_eq!(check_identity(&target, None), Identity::Verified);
    }

    #[test]
    fn installed_guard_refuses_writable_targets_even_with_a_matching_identity_3911() {
        let dir = crate::test_support::disk_backed_tempdir("guard-writable-target");
        let home = dir.path().canonicalize().unwrap();
        let install = home.join(".rsi-seed/install");
        std::fs::create_dir_all(&install).unwrap();
        for location in [
            ".rsi/sandboxes/worker/target/release",
            "target/release",
            "other",
        ] {
            let writable = home.join(location);
            std::fs::create_dir_all(&writable).unwrap();
            let exe = script(&writable, "exit 0");
            let sibling = install.join(GUARD_BIN);
            std::os::unix::fs::symlink(&exe, &sibling).unwrap();
            let refusal = InstalledToolError::UntrustedPath(writable.clone());
            assert_eq!(installed_tool_in_home(&install, &home), Err(refusal));
            // A self-authored digest/tree record cannot grant installed trust.
            record(
                &exe,
                &"a".repeat(40),
                &sha256_hex(&std::fs::read(&exe).unwrap()),
            );
            assert_eq!(
                installed_tool_in_home(&install, &home),
                Err(InstalledToolError::UntrustedPath(writable.clone()))
            );
            assert_eq!(
                installed_tool_in_home(&writable, &home),
                Err(InstalledToolError::UntrustedPath(writable))
            );
            std::fs::remove_file(&sibling).unwrap();
        }
    }

    #[test]
    fn installed_guard_refuses_redirected_install_directories_and_identity_records_3911() {
        let dir = crate::test_support::disk_backed_tempdir("guard-redirected-install");
        let home = dir.path().canonicalize().unwrap();
        let writable = home.join(".rsi-seed/sandboxes/worker/target/release");
        std::fs::create_dir_all(&writable).unwrap();
        script(&writable, "exit 0");
        let install = home.join(".rsi-seed/install");
        std::os::unix::fs::symlink(&writable, &install).unwrap();
        assert_eq!(
            installed_tool_in_home(&install, &home),
            Err(InstalledToolError::UntrustedPath(writable.clone()))
        );
        std::fs::remove_file(&install).unwrap();
        std::fs::create_dir(&install).unwrap();
        let exe = script(&install, "exit 0");
        let foreign_record = writable.join("identity.json");
        std::fs::write(&foreign_record, "{}").unwrap();
        std::os::unix::fs::symlink(&foreign_record, identity_path(&exe)).unwrap();
        assert_eq!(
            installed_tool_in_home(&install, &home),
            Err(InstalledToolError::UntrustedPath(foreign_record))
        );
    }

    #[test]
    fn an_identity_record_binds_the_binary_and_the_target_tree() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "exit 0");
        assert_eq!(check_identity(&exe, Some("a")), Identity::Absent);

        let tree = "a".repeat(40);
        let digest = sha256_hex(&std::fs::read(&exe).unwrap());
        record(&exe, &tree, &digest);
        assert_eq!(check_identity(&exe, Some(&tree)), Identity::Verified);
        assert_eq!(check_identity(&exe, None), Identity::Verified);
        let Identity::Refused(reason) = check_identity(&exe, Some(&"b".repeat(40))) else {
            panic!("another target's tree must be refused")
        };
        assert!(reason.contains("not the target's tree"), "{reason}");

        // The binary changed after it was recorded.
        std::fs::write(&exe, "#!/bin/sh\nexit 1\n").unwrap();
        let Identity::Refused(reason) = check_identity(&exe, Some(&tree)) else {
            panic!("a changed binary must be refused")
        };
        assert!(reason.contains("recorded digest"), "{reason}");

        // A record that cannot be parsed never degrades to "no record".
        std::fs::write(identity_path(&exe), "not json").unwrap();
        assert!(matches!(
            check_identity(&exe, Some(&tree)),
            Identity::Refused(_)
        ));
        record(&exe, "short", &digest);
        assert!(matches!(check_identity(&exe, None), Identity::Refused(_)));
    }

    #[test]
    fn a_recorded_tool_is_trusted_only_for_the_tree_of_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("file"), "x\n").unwrap();
        git(&["add", "file"]);
        git(&["commit", "-q", "-m", "one"]);
        let target = git(&["rev-parse", "HEAD"]);
        let tree = git(&["rev-parse", "HEAD^{tree}"]);
        std::fs::write(repo.join("file"), "y\n").unwrap();
        git(&["commit", "-qam", "two"]);
        let other = git(&["rev-parse", "HEAD"]);

        let exe = script(dir.path(), "exit 0");
        // No record: the interim installed tool is trusted for any target.
        assert_eq!(
            authenticated(exe.clone(), &repo, &target),
            Some(exe.clone())
        );
        record(&exe, &tree, &sha256_hex(&std::fs::read(&exe).unwrap()));
        assert_eq!(
            authenticated(exe.clone(), &repo, &target),
            Some(exe.clone())
        );
        assert_eq!(authenticated(exe.clone(), &repo, &other), None);
        // A target the repository cannot read has no tree: refused, not guessed.
        assert_eq!(authenticated(exe.clone(), &repo, &"9".repeat(40)), None);
        assert_eq!(authenticated(exe, &repo, ""), None);
    }

    fn installed_identity_record(commit: &str, tree: &str, digest: &str) -> String {
        format!(
            "{{\"schema\":1,\"scope\":\"installed\",\"commit\":\"{commit}\",\"tree\":\"{tree}\",\"binary_sha256\":\"{digest}\"}}\n"
        )
    }

    #[test]
    fn installed_guard_identity_binds_the_binary_across_targets_918() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "exit 0");
        let digest = sha256_hex(&std::fs::read(&exe).unwrap());
        let (commit, tree) = ("c".repeat(40), "a".repeat(40));
        let text = installed_identity_record(&commit, &tree, &digest);
        std::fs::write(identity_path(&exe), &text).unwrap();
        assert!(has_installed_record(&exe));
        assert_eq!(check_identity(&exe, None), Identity::Verified);
        assert_eq!(
            check_identity(&exe, Some(&"b".repeat(40))),
            Identity::Verified
        );
        for target in [&commit, &"b".repeat(40)] {
            assert_eq!(
                authenticated(exe.clone(), dir.path(), target),
                Some(exe.clone())
            );
        }

        record(&exe, &tree, &digest);
        assert!(!has_installed_record(&exe));
        std::fs::write(identity_path(&exe), &text).unwrap();
        std::fs::write(&exe, "changed guard").unwrap();
        let Identity::Refused(reason) = check_identity(&exe, None) else {
            panic!("a tampered installed guard must be refused")
        };
        assert!(reason.contains("recorded digest"), "{reason}");
        assert_eq!(authenticated(exe, dir.path(), &commit), None);
    }

    #[test]
    fn installed_guard_records_require_valid_scope_ids_and_digest_926() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "exit 0");
        let digest = sha256_hex(&std::fs::read(&exe).unwrap());
        let (commit, tree) = ("c".repeat(40), "a".repeat(40));
        let text = installed_identity_record(&commit, &tree, &digest);
        let target = "b".repeat(40);
        for valid in [
            text.clone(),
            installed_identity_record(&"c".repeat(64), &"a".repeat(64), &digest),
            text.trim_end().to_owned(),
            text.replace(',', ", ").replace(':', ": "),
            format!(
                "{{\"scope\":\"installed\",\"schema\":1,\"commit\":\"{commit}\",\"tree\":\"{tree}\",\"binary_sha256\":\"{digest}\"}}\n"
            ),
            text.replacen('{', "{\"note\":\"x\",", 1),
        ] {
            std::fs::write(identity_path(&exe), &valid).unwrap();
            assert_eq!(
                check_identity(&exe, Some(&target)),
                Identity::Verified,
                "{valid:?}"
            );
        }
        for invalid in [
            format!("{{\"schema\":1,\"scope\":\"installed\",\"binary_sha256\":\"{digest}\"}}\n"),
            installed_identity_record(&commit, &"a".repeat(39), &digest),
            installed_identity_record(&commit, &tree, &digest.to_uppercase()),
            installed_identity_record(&commit, &tree, &"e".repeat(64)),
            text.replace(",\"scope\":\"installed\"", ""),
            text.replace("installed", "pinned"),
            text.replace("\"schema\":1", "\"schema\":2"),
            text.replace("}\n", "}x\n"),
            text.replace("}\n", "}\0"),
            text.replace("}\n", ",\"binary_sha256\":\"bad\"}\n"),
        ] {
            std::fs::write(identity_path(&exe), &invalid).unwrap();
            assert!(
                matches!(check_identity(&exe, Some(&target)), Identity::Refused(_)),
                "{invalid:?}"
            );
        }
    }
}

/// The portable path (#361): off Unix there is no process group, so only the
/// direct child is killed on a deadline; a guard that cannot start is still a
/// failed run, never a refusal and never a pass.
#[cfg(all(test, not(unix)))]
mod portable_tests {
    use super::*;

    #[test]
    fn a_missing_executable_is_a_failed_run_on_every_platform() {
        let run = run_guard(
            Path::new("nonexistent-seed-repo-guard"),
            "x",
            &[],
            &std::env::temp_dir(),
            Vec::<(OsString, OsString)>::new(),
            Duration::from_secs(1),
        );
        assert!(matches!(run, GuardRun::Failed(_)), "{run:?}");
    }
}

#[cfg(test)]
mod zero_floor_tests {
    use super::*;

    #[test]
    fn coverage_facts_keep_only_the_floor_inputs_for_changed_packages() {
        let tests = [
            (
                "/toolchain/cargo",
                vec!["test", "-p", "a", "-p", "b", "--lib"],
            ),
            ("cargo", vec!["test", "-p", "a", "--", "--exact", "one"]),
            (
                "cargo",
                vec!["nextest", "run", "-p", "a", "-E", "test(=one)"],
            ),
            ("cargo", vec!["test", "-p", "observer"]),
            ("cargo", vec!["check", "-p", "rsid"]),
            ("cargo", vec!["test", "-p"]),
            ("cargo", vec![]),
            ("scripts/run-rsid-test-shards.sh", vec!["shard", "store-01"]),
            ("scripts/run-rsid-test-shards.sh", vec!["shard", "store-02"]),
        ];
        let tests: Vec<_> = tests
            .into_iter()
            .map(|(p, a)| (p, a.into_iter().map(str::to_owned).collect::<Vec<_>>()))
            .collect();
        let args = zero_floor_args(
            "base",
            "head",
            &["a".into(), "b".into(), "rsid".into(), "rsid-store".into()],
            tests.iter().map(|(p, a)| (*p, a.as_slice())),
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&args[3]).unwrap(),
            serde_json::json!([
                ["cargo", ["nextest", "-p", "a"]],
                ["cargo", ["test", "-p", "a"]],
                ["cargo", ["test", "-p", "b"]],
                ["scripts/run-rsid-test-shards.sh", []],
            ])
        );
        let args = zero_floor_args(
            "base",
            "head",
            &["uncovered".into()],
            tests.iter().map(|(p, a)| (*p, a.as_slice())),
        );
        assert_eq!(args[3], "[]");
    }

    #[test]
    fn the_zero_floor_arguments_and_verdict_keep_the_guard_contract() {
        let tests = [("cargo", vec!["test".into(), "-p".into(), "a".into()])];
        let args = zero_floor_args(
            "base",
            "head",
            &["a".to_owned(), "b".to_owned()],
            tests.iter().map(|(p, a)| (*p, a.as_slice())),
        );
        assert_eq!(args[..3], ["base", "head", "a,b"]);
        assert_eq!(args[3], r#"[["cargo",["test","-p","a"]]]"#);
        let exited = |code, out: &str, err: &str| GuardRun::Exited {
            code,
            stdout: out.as_bytes().to_vec(),
            stderr: err.to_owned(),
        };
        assert_eq!(
            zero_floor_verdict(&exited(0, "zero_test_floor=satisfied\n", "")).unwrap(),
            "zero_test_floor=satisfied"
        );
        let refused =
            zero_floor_verdict(&exited(1, "", "changed_package_zero_tests: pkg x")).unwrap_err();
        assert!(
            refused.starts_with("changed_package_zero_tests: pkg"),
            "{refused}"
        );
        for run in [
            exited(2, "", "usage"),
            GuardRun::TimedOut,
            GuardRun::Failed("no trusted".into()),
        ] {
            assert!(
                zero_floor_verdict(&run)
                    .unwrap_err()
                    .starts_with("landing_zero_floor_unavailable: ")
            );
        }
    }
}
