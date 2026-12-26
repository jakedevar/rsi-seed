// #9488: git 2.98 made `hook.<event>.enabled=false` stop the hooks-directory hook too, so the running git's switch is proved by running it.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

pub const HOOK_ISOLATION_UNPROVEN: &str = "git_hook_isolation_unproven";

const PROBE_BOUND: Duration = Duration::from_secs(10);

// Format: inclusive (major, minor) bounds of the git releases this daemon's hook isolation was tested on.
pub const TESTED_GIT_RANGE: ((u32, u32), (u32, u32)) = ((2, 56), (2, 98));

const DIRECTORY_MARK: &str = "rsi-directory-hook";

const CONFIGURED_MARK: &str = "rsi-configured-hook";

const PROBE_HOOK_NAME: &str = "hook-switch-probe";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookSwitch {
    ConfiguredOnly,
    Every,
}

// #1657: distinguish git with event-wide hook.<event>.enabled=false from git 2.54-style per-name-only hook.<name>.enabled=false.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HookIsolationMode {
    EventSwitch(HookSwitch),
    PerNameOnly,
}

impl HookSwitch {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfiguredOnly => "configured_hooks_only",
            Self::Every => "every_hook",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GitIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
    length: u64,
    modified: Option<SystemTime>,
    exec_path: Option<OsString>,
}

static SWITCHES: Mutex<Option<HashMap<GitIdentity, HookIsolationMode>>> = Mutex::new(None);

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static FORCED: std::cell::Cell<Option<HookIsolationMode>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-seam"))]
pub fn with_hook_switch_for_test<T>(switch: HookSwitch, f: impl FnOnce() -> T) -> T {
    let previous = FORCED.with(|cell| cell.replace(Some(HookIsolationMode::EventSwitch(switch))));
    let result = f();
    FORCED.with(|cell| cell.set(previous));
    result
}

// #1657: test seam to exercise per-name-only hook isolation on non-Linux Unix.
#[cfg(all(test, unix, not(target_os = "linux")))]
pub(super) fn with_hook_isolation_mode_for_test<T>(
    mode: HookIsolationMode,
    f: impl FnOnce() -> T,
) -> T {
    let previous = FORCED.with(|cell| cell.replace(Some(mode)));
    let result = f();
    FORCED.with(|cell| cell.set(previous));
    result
}

fn command_env(command: &Command, name: &str) -> Option<OsString> {
    match command.get_envs().find(|(key, _)| *key == name) {
        Some((_, value)) => value.map(OsStr::to_owned),
        None => rsi_common::identity::env_var_os(name),
    }
}

fn resolve_program(program: &OsStr, path: Option<&OsStr>) -> Option<PathBuf> {
    let named = Path::new(program);
    if named.components().count() > 1 {
        return std::fs::canonicalize(named).ok();
    }
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| executable_names(&dir, named))
        .find(|candidate| is_executable_file(candidate))
        .and_then(|found| std::fs::canonicalize(found).ok())
}

#[cfg(unix)]
fn executable_names(dir: &Path, named: &Path) -> Vec<PathBuf> {
    vec![dir.join(named)]
}

#[cfg(not(unix))]
fn executable_names(dir: &Path, named: &Path) -> Vec<PathBuf> {
    vec![dir.join(named), dir.join(named).with_extension("exe")]
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn identity(git: &Path, exec_path: Option<OsString>) -> Result<GitIdentity, String> {
    let meta = std::fs::metadata(git)
        .map_err(|error| format!("git at {} is unreadable: {error}", git.display()))?;
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt as _;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (device, inode) = (0, 0);
    Ok(GitIdentity {
        path: git.to_path_buf(),
        device,
        inode,
        length: meta.len(),
        modified: meta.modified().ok(),
        exec_path,
    })
}

/// # Errors
/// The command carries a malformed `sandbox-exec` wrapper, its git cannot be found, or the probe cannot prove its switch in time.
pub fn hook_switch_of(command: &Command) -> Result<HookSwitch, String> {
    match hook_isolation_mode_within(command, None)? {
        HookIsolationMode::EventSwitch(switch) => Ok(switch),
        HookIsolationMode::PerNameOnly => Err(
            "git ran a configured hook that hook.reference-transaction.enabled=false names".into(),
        ),
    }
}

// #1657: prove and cache host git's hook isolation mode before installing a daemon probe hook.
pub(super) fn warm_host_git_hook_isolation_mode() {
    let path = rsi_common::identity::env_var_os("PATH");
    let exec_path = rsi_common::identity::env_var_os("GIT_EXEC_PATH");
    let _ = hook_isolation_mode_for_program(
        OsStr::new("git"),
        path.as_deref(),
        exec_path.as_deref(),
        None,
    );
}

// #1657: prove and cache whether git supports event-wide or only per-name hook disabling within the caller's deadline.
pub(super) fn hook_isolation_mode_within(
    command: &Command,
    caller_deadline: Option<Instant>,
) -> Result<HookIsolationMode, String> {
    let (program, _) = super::unwrap_command(command)?;
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(forced) = FORCED.with(std::cell::Cell::get) {
        return Ok(forced);
    }
    let path = command_env(command, "PATH");
    let exec_path = command_env(command, "GIT_EXEC_PATH");
    hook_isolation_mode_for_program(
        program,
        path.as_deref(),
        exec_path.as_deref(),
        caller_deadline,
    )
}

fn hook_isolation_mode_for_program(
    program: &OsStr,
    path: Option<&OsStr>,
    exec_path: Option<&OsStr>,
    caller_deadline: Option<Instant>,
) -> Result<HookIsolationMode, String> {
    let git = resolve_program(program, path).ok_or_else(|| {
        format!(
            "{} is not an executable on the command's PATH",
            program.to_string_lossy()
        )
    })?;
    let key = identity(&git, exec_path.map(OsStr::to_owned))?;
    if let Some(known) = SWITCHES
        .lock()
        .ok()
        .and_then(|cache| cache.as_ref()?.get(&key).copied())
    {
        return Ok(known);
    }
    let mode = probe(&git, path, exec_path, caller_deadline)?;
    if let Ok(mut cache) = SWITCHES.lock() {
        cache.get_or_insert_with(HashMap::new).insert(key, mode);
    }
    Ok(mode)
}

struct ProbeDir(PathBuf);

impl ProbeDir {
    fn create() -> Result<Self, String> {
        let path =
            std::env::temp_dir().join(format!("rsi-git-hook-switch-{}", uuid::Uuid::new_v4()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&path)
            .map_err(|error| format!("the hook switch probe has no directory: {error}"))?;
        Ok(Self(path))
    }
}

impl Drop for ProbeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_hook(path: &Path, body: &str) -> Result<(), String> {
    std::fs::write(path, body)
        .map_err(|error| format!("the probe hook was not written: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("the probe hook is not executable: {error}"))?;
    }
    Ok(())
}

struct Probe<'a> {
    git: &'a Path,
    home: &'a Path,
    path: Option<&'a OsStr>,
    exec_path: Option<&'a OsStr>,
    deadline: Instant,
}

impl Probe<'_> {
    fn command(&self, cwd: &Path, args: &[&OsStr]) -> Command {
        let mut command = Command::new(self.git);
        command
            .env_clear()
            .env("HOME", self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .current_dir(cwd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(path) = self.path {
            command.env("PATH", path);
        }
        if let Some(exec_path) = self.exec_path {
            command.env("GIT_EXEC_PATH", exec_path);
        }
        command
    }

    fn run(&self, command: Command) -> Result<Vec<u8>, String> {
        // #1657: run the self-contained hook-switch probe without applying the worker-repo daemon probe hook.
        super::worker_exec::run_probe_unhooked(command, Some(self.deadline))
    }
}

fn took(repo: &Path, mark: &str) -> bool {
    let file = repo.join(mark);
    let present = std::fs::symlink_metadata(&file).is_ok();
    let _ = std::fs::remove_file(&file);
    present
}

fn probe(
    git: &Path,
    path: Option<&OsStr>,
    exec_path: Option<&OsStr>,
    caller_deadline: Option<Instant>,
) -> Result<HookIsolationMode, String> {
    let now = Instant::now();
    let own = now + PROBE_BOUND;
    let deadline = caller_deadline.map_or(own, |caller| caller.min(own));
    if now >= deadline {
        return Err("the hook switch probe has no time left before its caller's deadline".into());
    }
    let dir = ProbeDir::create()?;
    let probe = Probe {
        git,
        home: &dir.0,
        path,
        exec_path,
        deadline,
    };
    let repo = dir.0.join("repo");
    let hooks = dir.0.join("hooks");
    std::fs::create_dir(&hooks)
        .map_err(|error| format!("the probe hooks directory failed: {error}"))?;
    write_hook(
        &hooks.join("reference-transaction"),
        &format!("#!/bin/sh\n: > {DIRECTORY_MARK}\n"),
    )?;
    let os = OsStr::new;
    probe.run(probe.command(
        &dir.0,
        &[os("init"), os("-q"), os("--template="), repo.as_os_str()],
    ))?;
    let configured = format!(": > {CONFIGURED_MARK}");
    let command_key = format!("hook.{PROBE_HOOK_NAME}.command");
    let event_key = format!("hook.{PROBE_HOOK_NAME}.event");
    for (key, value) in [
        (command_key.as_str(), configured.as_str()),
        (event_key.as_str(), "reference-transaction"),
    ] {
        probe.run(probe.command(&repo, &[os("config"), os(key), os(value)]))?;
    }
    let object = probe.run(probe.command(&repo, &[os("hash-object"), os("-w"), os("--stdin")]))?;
    let object =
        String::from_utf8(object).map_err(|_| "the probe object id is not UTF-8".to_owned())?;
    let mut hooks_config = OsString::from("core.hooksPath=");
    hooks_config.push(&hooks);
    let update = |name: &str, disable_key: Option<&str>| -> Result<(bool, bool), String> {
        let reference = format!("refs/seed/hook-switch/{name}");
        let mut command = probe.command(
            &repo,
            &[
                os("-c"),
                &hooks_config,
                os("update-ref"),
                os(&reference),
                os(object.trim()),
            ],
        );
        if let Some(key) = disable_key {
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", key)
                .env("GIT_CONFIG_VALUE_0", "false");
        }
        probe.run(command)?;
        Ok((took(&repo, DIRECTORY_MARK), took(&repo, CONFIGURED_MARK)))
    };
    let (directory_ran, _configured_hooks_exist) = update("control", None)?;
    if !directory_ran {
        return Err(
            "the probe's hooks-directory hook did not run, so the switch cannot be judged".into(),
        );
    }
    match update("switched", Some("hook.reference-transaction.enabled"))? {
        (_, true) => {
            // #1657: prove per-name hook.<name>.enabled=false works before admitting git 2.54-style per-name isolation.
            let per_name_key = format!("hook.{PROBE_HOOK_NAME}.enabled");
            match update("per-name", Some(&per_name_key))? {
                (_, false) => Ok(HookIsolationMode::PerNameOnly),
                (_, true) => Err(
                    "git ran a configured hook that hook.reference-transaction.enabled=false and per-name disable both name".into(),
                ),
            }
        }
        (true, false) => Ok(HookIsolationMode::EventSwitch(HookSwitch::ConfiguredOnly)),
        (false, false) => Ok(HookIsolationMode::EventSwitch(HookSwitch::Every)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostGitReport {
    pub version: Result<String, String>,
    pub release: Option<(u32, u32, u32)>,
    pub tested: bool,
    pub switch: Result<HookSwitch, String>,
}

#[must_use]
pub fn parse_git_release(version: &str) -> Option<(u32, u32, u32)> {
    let number = version
        .trim()
        .strip_prefix("git version ")?
        .split_whitespace()
        .next()?;
    let mut parts = number.split('.').map(|part| {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    });
    let major = parts.next()??;
    let minor = parts.next()??;
    let patch = parts.next().flatten().unwrap_or(0);
    Some((major, minor, patch))
}

#[must_use]
pub fn is_tested_release(release: (u32, u32, u32)) -> bool {
    let (low, high) = TESTED_GIT_RANGE;
    (low..=high).contains(&(release.0, release.1))
}

#[must_use]
pub fn host_git_report() -> HostGitReport {
    let git = Command::new("git");
    let path = command_env(&git, "PATH");
    let version = resolve_program(git.get_program(), path.as_deref())
        .ok_or_else(|| "git is not on the daemon's PATH".to_owned())
        .and_then(|resolved| {
            let mut probe = Command::new(resolved);
            probe
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            super::worker_exec::run_probe(probe, Some(Instant::now() + PROBE_BOUND))
        })
        .and_then(|bytes| {
            String::from_utf8(bytes).map_err(|_| "git --version is not UTF-8".to_owned())
        })
        .map(|text| text.trim().to_owned());
    let release = version.as_deref().ok().and_then(parse_git_release);
    HostGitReport {
        tested: release.is_some_and(is_tested_release),
        release,
        version,
        switch: hook_switch_of(&git),
    }
}

// #9488: the env git exports to a hook it runs for `git`: its own env changes plus its `-c` options in GIT_CONFIG_PARAMETERS.
/// # Errors
/// `git` carries a malformed `sandbox-exec` wrapper.
pub fn hook_environment(git: &Command) -> Result<Vec<(OsString, Option<OsString>)>, String> {
    let (_, mut args) = super::unwrap_command(git)?;
    let mut env: Vec<(OsString, Option<OsString>)> = git
        .get_envs()
        .filter(|(key, value)| {
            let memfd_pin = *key == "GIT_CONFIG_SYSTEM"
                && value
                    .and_then(OsStr::to_str)
                    .is_some_and(|path| path.starts_with("/proc/self/fd/"));
            !memfd_pin && *key != "GIT_CONFIG_PARAMETERS"
        })
        .map(|(key, value)| (key.to_owned(), value.map(OsStr::to_owned)))
        .collect();
    let mut parameters = command_env(git, "GIT_CONFIG_PARAMETERS")
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default();
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else { break };
        if !text.starts_with('-') {
            break;
        }
        if text == "-c" {
            let Some(pair) = args.next().and_then(OsStr::to_str) else {
                break;
            };
            if !parameters.is_empty() {
                parameters.push(' ');
            }
            let (key, value) = pair
                .split_once('=')
                .map_or((pair, None), |(key, value)| (key, Some(value)));
            parameters.push_str(&sq_quote(key));
            parameters.push('=');
            if let Some(value) = value {
                parameters.push_str(&sq_quote(value));
            }
        } else if super::worker_exec::takes_value(text) {
            let _value = args.next();
        }
    }
    env.push((
        OsString::from("GIT_CONFIG_PARAMETERS"),
        (!parameters.is_empty()).then(|| OsString::from(parameters)),
    ));
    Ok(env)
}

// Format: git's sq_quote_buf: wrapped in single quotes, `'` as `'\''` and `!` as `'\!'`.
fn sq_quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        match c {
            '\'' => quoted.push_str("'\\''"),
            '!' => quoted.push_str("'\\!'"),
            _ => quoted.push(c),
        }
    }
    quoted.push('\'');
    quoted
}

#[derive(Debug, PartialEq, Eq)]
enum NamedHooks {
    Directory(PathBuf),
    Unresolved,
}

fn command_line_hooks(command: &Command) -> Result<Option<NamedHooks>, String> {
    let (_, mut args) = super::unwrap_command(command)?;
    let mut named = command
        .get_envs()
        .find(|(key, _)| *key == "GIT_CONFIG_PARAMETERS")
        .and_then(|(_, value)| value?.to_str())
        .is_some_and(|value| value.to_ascii_lowercase().contains("core.hookspath"))
        .then_some(NamedHooks::Unresolved);
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else { break };
        if !text.starts_with('-') {
            break;
        }
        let pair = match text {
            "-c" => args
                .next()
                .and_then(OsStr::to_str)
                .map(|pair| (pair, false)),
            "--config-env" => args.next().and_then(OsStr::to_str).map(|pair| (pair, true)),
            _ => {
                let joined = text.strip_prefix("--config-env=");
                if joined.is_none() && super::worker_exec::takes_value(text) {
                    let _value = args.next();
                }
                joined.map(|pair| (pair, true))
            }
        };
        let Some((pair, from_env)) = pair else {
            continue;
        };
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if !key.eq_ignore_ascii_case("core.hookspath") {
            continue;
        }
        let directory = if from_env {
            command_env(command, value).map(PathBuf::from)
        } else {
            Some(PathBuf::from(value))
        };
        named = Some(directory.map_or(NamedHooks::Unresolved, NamedHooks::Directory));
    }
    Ok(named)
}

fn holds_no_hook(named: &NamedHooks) -> bool {
    match named {
        NamedHooks::Directory(dir) if dir == Path::new("/dev/null") => true,
        NamedHooks::Directory(dir) if dir.is_absolute() => match std::fs::read_dir(dir) {
            Ok(mut entries) => entries.next().is_none(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        },
        _ => false,
    }
}

// #9488: a trusted hooks directory on the command line runs only where the event switch still leaves it alone.
pub(super) fn trusted_hooks_isolated(command: &Command) -> Result<(), String> {
    let Some(named) = command_line_hooks(command)? else {
        return Ok(());
    };
    if holds_no_hook(&named) {
        return Ok(());
    }
    match hook_switch_of(command) {
        Ok(HookSwitch::ConfiguredOnly) => Ok(()),
        Ok(HookSwitch::Every) => Err(format!(
            "{HOOK_ISOLATION_UNPROVEN}: this git applies hook.<event>.enabled=false to the hooks directory too, so a trusted hooks directory cannot run without letting configured hooks run"
        )),
        Err(why) => Err(format!("{HOOK_ISOLATION_UNPROVEN}: {why}")),
    }
}

#[cfg(test)]
#[path = "hook_isolation_tests.rs"]
mod tests;
