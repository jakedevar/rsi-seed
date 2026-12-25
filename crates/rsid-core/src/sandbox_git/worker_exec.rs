//! #7809: daemon git in a worker-writable tree never runs a command named by worker-scope config.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

mod exec_fence;
pub use exec_fence::WorkerExecGuard;

pub const DISARM_REFUSED_COUNT: &str = "refused-7809";

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

const PROBE_OUTPUT_CAP: usize = 1024 * 1024;

const MAX_NEUTRALISED_ENTRIES: usize = 512;

const MAX_SUBMODULE_REPOS: usize = 16;

const TRUSTED_SCOPES: &[&str] = &["system", "global", "command"];

const CONFIG_LIST_ARGS: &[&str] = &["config", "--list", "--show-scope", "--show-origin", "-z"];

const GITLINK_LIST_ARGS: &[&str] = &["ls-files", "--stage", "-z", "--full-name", "--", ":/"];

// #8570: fixed-name exec keys pinned whether or not the listing saw them, so a write after the probe cannot reach git.
const ALWAYS_PINNED: &[&str] = &[
    "core.askpass",
    "gpg.program",
    "gpg.openpgp.program",
    "gpg.x509.program",
    "gpg.ssh.program",
    "gpg.ssh.defaultkeycommand",
];

// #8570: subcommands that compare no work tree, so git never starts a `status` inside a submodule for them.
const NO_SUBMODULE_WALK: &[&str] = &[
    "cat-file",
    "config",
    "diff-tree",
    "for-each-ref",
    "hash-object",
    "log",
    "ls-remote",
    "ls-tree",
    "merge-base",
    "name-rev",
    "rev-list",
    "rev-parse",
    "show",
    "show-ref",
    "symbolic-ref",
    "update-ref",
    "verify-commit",
];

// #8570: git's local_repo_env minus the two config carriers it keeps, which git clears for a submodule child.
const SUBMODULE_CLEARED_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
];

// #7822: probe and operation share one explicit repository selection, whether or not the caller cleared its env.
const REPOSITORY_SELECTION_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_CONFIG_PARAMETERS",
];

const PINNED_FROM_DAEMON_ENV: &[&str] = &["GIT_CEILING_DIRECTORIES"];

// #7822: what the operation starts from before its own env changes; the probe is built from the same base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseEnv {
    Daemon,
    Cleared,
}

// #7822: one absolute deadline for preparation, probe and operation; `None` is unbounded but the probe still stops at its own cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeBounds {
    pub deadline: Option<Instant>,
    pub base: BaseEnv,
}

impl ProbeBounds {
    pub const DAEMON_UNBOUNDED: Self = Self {
        deadline: None,
        base: BaseEnv::Daemon,
    };

    #[must_use]
    pub fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

const VALUED_GLOBAL_OPTIONS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--config-env",
    "--attr-source",
    "--super-prefix",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Neutral {
    Value(&'static str),
    HelperList,
    DisableHook,
}

fn neutral_for(name: &str) -> Option<Neutral> {
    let (section, rest) = name.split_once('.')?;
    let (subsection, key) = match rest.rsplit_once('.') {
        Some((subsection, key)) => (Some(subsection), key),
        None => (None, rest),
    };
    let section = section.to_ascii_lowercase();
    let key = key.to_ascii_lowercase();
    let neutral = match (section.as_str(), subsection, key.as_str()) {
        ("filter", Some(_), "clean" | "smudge" | "process")
        | ("diff", Some(_), "command")
        | ("diff", None, "external")
        | ("merge", Some(_), "driver")
        | ("trailer", Some(_), "command" | "cmd")
        | ("core", None, "askpass")
        | ("gpg", _, "defaultkeycommand") => Neutral::Value(""),
        ("filter", Some(_), "required") => Neutral::Value("false"),
        ("diff", Some(_), "textconv") => Neutral::Value("cat"),
        ("remote", Some(_), "uploadpack") => Neutral::Value("git-upload-pack"),
        ("remote", Some(_), "receivepack") => Neutral::Value("git-receive-pack"),
        ("remote", Some(_), "vcs") => Neutral::Value(""),
        ("gpg", None | Some("openpgp"), "program") => Neutral::Value("gpg"),
        ("gpg", Some("x509"), "program") => Neutral::Value("gpgsm"),
        ("gpg", Some("ssh"), "program") => Neutral::Value("ssh-keygen"),
        ("credential", _, "helper") => Neutral::HelperList,
        ("hook", Some(_), "command" | "event") => Neutral::DisableHook,
        _ => return None,
    };
    Some(neutral)
}

#[derive(Debug, Default)]
struct Listing {
    trusted: Vec<(String, String)>,
    worker_exec: BTreeSet<String>,
    system_config: Option<PathBuf>,
}

// #7823: trust follows the file a value was read from, so an include into a worker-writable root is untrusted in any scope.
pub(super) fn trusted_origin(scope: &str, origin: &str) -> bool {
    if scope == "command" {
        return origin == "command line:";
    }
    let Some(path) = origin.strip_prefix("file:").map(Path::new) else {
        return false;
    };
    path.is_absolute()
        && !super::is_sandbox_path(path)
        && std::fs::canonicalize(path).is_ok_and(|real| !super::is_sandbox_path(&real))
}

fn parse_listing(bytes: &[u8]) -> Result<Listing, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "config listing is not UTF-8".to_owned())?;
    let mut fields = text.split('\0');
    let mut listing = Listing::default();
    loop {
        let Some(scope) = fields.next() else { break };
        if scope.is_empty() {
            if fields.next().is_some() {
                return Err("config listing has an empty scope".into());
            }
            break;
        }
        let (Some(origin), Some(entry)) = (fields.next(), fields.next()) else {
            return Err("config listing ends inside an entry".into());
        };
        let (name, value) = entry.split_once('\n').unwrap_or((entry, ""));
        if TRUSTED_SCOPES.contains(&scope) && trusted_origin(scope, origin) {
            if scope == "system" && listing.system_config.is_none() {
                listing.system_config = origin.strip_prefix("file:").map(PathBuf::from);
            }
            listing.trusted.push((name.to_owned(), value.to_owned()));
        } else if neutral_for(name).is_some() {
            listing.worker_exec.insert(name.to_owned());
        }
    }
    Ok(listing)
}

fn neutralising_entries(listing: &Listing) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut last_trusted: HashMap<&str, &str> = HashMap::new();
    for (name, value) in &listing.trusted {
        last_trusted.insert(name.as_str(), value.as_str());
    }
    let names: BTreeSet<&str> = listing
        .worker_exec
        .iter()
        .map(String::as_str)
        .chain(ALWAYS_PINNED.iter().copied())
        .collect();
    for name in names {
        match neutral_for(name) {
            Some(Neutral::Value(fallback)) => {
                let value = last_trusted.get(name).copied().unwrap_or(fallback);
                entries.push((name.to_owned(), value.to_owned()));
            }
            Some(Neutral::DisableHook) => {
                if let Some((hook, _)) = name.rsplit_once('.') {
                    entries.push((format!("{hook}.enabled"), "false".to_owned()));
                }
            }
            Some(Neutral::HelperList) | None => {}
        }
    }
    entries.push(("credential.helper".into(), String::new()));
    entries.extend(
        listing
            .trusted
            .iter()
            .filter(|(name, _)| neutral_for(name) == Some(Neutral::HelperList))
            .cloned(),
    );
    entries
}

pub(super) fn takes_value(option: &str) -> bool {
    VALUED_GLOBAL_OPTIONS.contains(&option)
}

fn global_options(command: &Command) -> Result<Vec<&OsStr>, String> {
    let mut prefix = Vec::new();
    let (_, mut args) = super::unwrap_command(command)?;
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else { break };
        if !text.starts_with('-') {
            break;
        }
        prefix.push(arg);
        if takes_value(text)
            && let Some(value) = args.next()
        {
            prefix.push(value);
        }
    }
    Ok(prefix)
}

fn pin_repository_selection(command: &mut Command) {
    for name in REPOSITORY_SELECTION_ENV {
        if command.get_envs().any(|(key, _)| key == OsStr::new(name)) {
            continue;
        }
        match rsi_common::identity::env_var_os(name)
            .filter(|_| PINNED_FROM_DAEMON_ENV.contains(name))
        {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
}

fn effective_env(
    command: &Command,
    base: BaseEnv,
    daemon: impl IntoIterator<Item = (OsString, OsString)>,
) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = match base {
        BaseEnv::Daemon => daemon.into_iter().collect(),
        BaseEnv::Cleared => BTreeMap::new(),
    };
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => env.insert(key.to_owned(), value.to_owned()),
            None => env.remove(key),
        };
    }
    env.remove(OsStr::new("GIT_CONFIG"));
    env
}

// #8570: `submodule` is `None` for the operation's own repository, else the directory git enters for a submodule child.
fn repo_probe(
    command: &Command,
    base: BaseEnv,
    submodule: Option<&Path>,
    args: &[&str],
) -> Result<Command, String> {
    let (git, _) = super::unwrap_command(command)?;
    let mut probe = Command::new(git);
    probe.env_clear().envs(effective_env(
        command,
        base,
        rsi_common::identity::env_for_child(),
    ));
    match submodule {
        None => {
            if let Some(dir) = command.get_current_dir() {
                probe.current_dir(dir);
            }
            probe.args(global_options(command)?);
        }
        Some(dir) => {
            for name in SUBMODULE_CLEARED_ENV {
                probe.env_remove(name);
            }
            probe.current_dir(dir).env("GIT_DIR", ".git");
        }
    }
    probe
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(probe)
}

fn walks_submodules(command: &Command) -> Result<bool, String> {
    let (_, mut args) = super::unwrap_command(command)?;
    let prefix_len = global_options(command)?.len();
    Ok(args
        .nth(prefix_len)
        .and_then(OsStr::to_str)
        .is_none_or(|subcommand| !NO_SUBMODULE_WALK.contains(&subcommand)))
}

fn read_gitlinks(stdout: ChildStdout) -> Result<BTreeSet<String>, String> {
    let mut gitlinks = BTreeSet::new();
    let mut refusal = None;
    for record in BufReader::new(stdout).split(b'\0') {
        let record = record.map_err(|error| format!("index probe output unreadable: {error}"))?;
        let Some(entry) = record.strip_prefix(b"160000 ") else {
            continue;
        };
        if refusal.is_some() {
            continue;
        }
        let path = entry.splitn(2, |byte| *byte == b'\t').nth(1);
        match path.map(std::str::from_utf8) {
            Some(Ok(path)) if gitlinks.contains(path) || gitlinks.len() < MAX_SUBMODULE_REPOS => {
                gitlinks.insert(path.to_owned());
            }
            Some(Ok(_)) => {
                refusal = Some(format!(
                    "the index names over {MAX_SUBMODULE_REPOS} gitlinks"
                ));
            }
            Some(Err(_)) => refusal = Some("a gitlink path is not UTF-8".to_owned()),
            None => refusal = Some("index probe entry has no path".to_owned()),
        }
    }
    refusal.map_or(Ok(gitlinks), Err)
}

fn exec_listing(
    command: &Command,
    base: BaseEnv,
    enter_same_tree: &impl Fn(&mut Command),
    deadline: Instant,
) -> Result<Listing, String> {
    let probe = |submodule: Option<&Path>, args: &[&str]| -> Result<Command, String> {
        let mut probe = repo_probe(command, base, submodule, args)?;
        if submodule.is_none() {
            enter_same_tree(&mut probe);
        }
        Ok(probe)
    };
    let mut listing = parse_listing(&run_probe(probe(None, CONFIG_LIST_ARGS)?, Some(deadline))?)?;
    if !walks_submodules(command)? {
        return Ok(listing);
    }
    let mut pending: Vec<Option<PathBuf>> = vec![None];
    let mut submodules = 0;
    while let Some(repo) = pending.pop() {
        if let Some(dir) = repo.as_deref() {
            submodules += 1;
            if submodules > MAX_SUBMODULE_REPOS {
                return Err(format!(
                    "the tree holds over {MAX_SUBMODULE_REPOS} submodules"
                ));
            }
            let own = parse_listing(&run_probe(
                probe(Some(dir), CONFIG_LIST_ARGS)?,
                Some(deadline),
            )?)?;
            listing.worker_exec.extend(own.worker_exec);
        }
        let gitlinks = run_probe_reading(
            probe(repo.as_deref(), GITLINK_LIST_ARGS)?,
            Some(deadline),
            read_gitlinks,
        )?;
        if gitlinks.is_empty() {
            continue;
        }
        let top = run_probe(
            probe(repo.as_deref(), &["rev-parse", "--show-toplevel"])?,
            Some(deadline),
        )?;
        let top =
            String::from_utf8(top).map_err(|_| "the work tree path is not UTF-8".to_owned())?;
        let top = Path::new(top.trim_end_matches('\n'));
        for gitlink in gitlinks {
            let dir = top.join(gitlink);
            if std::fs::symlink_metadata(dir.join(".git")).is_ok() {
                pending.push(Some(dir));
            }
        }
    }
    Ok(listing)
}

fn probe_deadline(now: Instant, caller: Option<Instant>) -> Option<Instant> {
    let own = now + PROBE_TIMEOUT;
    let deadline = caller.map_or(own, |caller| caller.min(own));
    (now < deadline).then_some(deadline)
}

pub(super) fn run_probe(probe: Command, caller: Option<Instant>) -> Result<Vec<u8>, String> {
    let bytes = run_probe_reading(probe, caller, |stdout| {
        let mut bytes = Vec::new();
        stdout
            .take(PROBE_OUTPUT_CAP as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("config probe output unreadable: {error}"))?;
        Ok(bytes)
    })?;
    if bytes.len() > PROBE_OUTPUT_CAP {
        return Err("config probe output exceeds its cap".into());
    }
    Ok(bytes)
}

// #9533: these commands are built independently of the command being
// hardened. Run the daemon's final environment and child restrictions on
// every probe, including the exec-path and hook-isolation queries.
static DAEMON_PROBE: std::sync::OnceLock<fn(&mut Command)> = std::sync::OnceLock::new();

pub fn install_daemon_probe_hook(hook: fn(&mut Command)) -> bool {
    DAEMON_PROBE.set(hook).is_ok()
}

fn run_probe_reading<T: Send + 'static>(
    mut probe: Command,
    caller: Option<Instant>,
    read: impl FnOnce(ChildStdout) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let deadline = probe_deadline(Instant::now(), caller)
        .ok_or_else(|| "config probe has no time left before its caller's deadline".to_owned())?;
    if let Some(hook) = DAEMON_PROBE.get() {
        hook(&mut probe);
    }
    let mut child = probe
        .spawn()
        .map_err(|error| format!("config probe did not start: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "config probe has no stdout".to_owned())?;
    let reader = std::thread::spawn(move || read(stdout));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            outcome => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match outcome {
                    Err(error) => format!("config probe wait failed: {error}"),
                    _ => "config probe timed out".to_owned(),
                });
            }
        }
    };
    let output = reader
        .join()
        .map_err(|_| "config probe reader panicked".to_owned())??;
    if !status.success() {
        return Err(format!("config probe exited {:?}", status.code()));
    }
    Ok(output)
}

pub(super) fn configured_entries(command: &Command) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let Some(count) = command
        .get_envs()
        .find(|(key, _)| *key == "GIT_CONFIG_COUNT")
        .and_then(|(_, value)| value?.to_str()?.parse::<usize>().ok())
    else {
        return entries;
    };
    let env = |name: String| {
        command
            .get_envs()
            .find(|(key, _)| *key == name.as_str())
            .and_then(|(_, value)| value?.to_str().map(str::to_owned))
    };
    for index in 0..count {
        if let (Some(key), Some(value)) = (
            env(format!("GIT_CONFIG_KEY_{index}")),
            env(format!("GIT_CONFIG_VALUE_{index}")),
        ) {
            entries.push((key, value));
        }
    }
    entries
}

pub(super) fn set_config_entries(command: &mut Command, entries: &[(String, String)]) {
    command.env("GIT_CONFIG_COUNT", entries.len().to_string());
    for (index, (key, value)) in entries.iter().enumerate() {
        command.env(format!("GIT_CONFIG_KEY_{index}"), key);
        command.env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
}

/// # Errors
/// The repository's config cannot be listed in time and in full, or names too many exec keys; `command` is then left so git refuses to run.
pub fn disarm_worker_exec(command: &mut Command) -> Result<(), String> {
    disarm_worker_exec_with(command, ProbeBounds::DAEMON_UNBOUNDED, |_| {})
}

/// # Errors
/// As [`disarm_worker_exec`]; the probe also fails once `bounds.deadline` has passed.
pub fn disarm_worker_exec_with(
    command: &mut Command,
    bounds: ProbeBounds,
    enter_same_tree: impl Fn(&mut Command),
) -> Result<(), String> {
    let guard = plan_worker_exec_disarm(command, bounds, enter_same_tree)?;
    guard.confine(command).map_err(|why| refuse(command, why))
}

// #8573: for a caller that spawns a different process than the one probed; it must `confine` that one.
/// # Errors
/// As [`disarm_worker_exec_with`].
pub fn plan_worker_exec_disarm(
    command: &mut Command,
    bounds: ProbeBounds,
    enter_same_tree: impl Fn(&mut Command),
) -> Result<WorkerExecGuard, String> {
    if let Err(why) = super::unwrap_command(command) {
        return Err(refuse(command, why));
    }
    pin_repository_selection(command);
    exec_fence::drop_stale_pins(command);
    let outcome = probe_deadline(Instant::now(), bounds.deadline)
        .ok_or_else(|| "config probe has no time left before its caller's deadline".to_owned())
        .and_then(|deadline| {
            let listing = exec_listing(command, bounds.base, &enter_same_tree, deadline)?;
            if listing.worker_exec.len() > MAX_NEUTRALISED_ENTRIES {
                return Err(format!(
                    "the repository config names {} exec keys",
                    listing.worker_exec.len()
                ));
            }
            let (program, args) = super::unwrap_command(command)?;
            let prefix_len = global_options(command)?.len();
            let guard = exec_fence::plan(&exec_fence::Operation {
                program,
                args: args.skip(prefix_len).collect(),
                env: effective_env(command, bounds.base, rsi_common::identity::env_for_child()),
                trusted: &listing.trusted,
                system_config: listing.system_config.as_deref(),
                deadline,
            })?;
            Ok((neutralising_entries(&listing), guard))
        });
    match outcome {
        Ok((extra, guard)) => {
            let mut entries = configured_entries(command);
            entries.extend(extra);
            set_config_entries(command, &entries);
            Ok(guard)
        }
        Err(why) => Err(refuse(command, why)),
    }
}

fn refuse(command: &mut Command, why: String) -> String {
    command.env("GIT_CONFIG_COUNT", DISARM_REFUSED_COUNT);
    tracing::warn!(%why, "daemon git in a worker tree refused: its exec keys cannot be disarmed");
    why
}

#[cfg(test)]
#[path = "worker_exec_tests.rs"]
mod tests;
