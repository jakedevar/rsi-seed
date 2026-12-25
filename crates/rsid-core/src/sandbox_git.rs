//! Sandbox git layouts and the hardening of daemon git inside a sandbox (#6635
//! S2, #7172). Pure data and command shaping, below the store: the store
//! allocates and runs git, `rsid-ops` ingests and reclaims.
//!
//! A *linked* sandbox is a `git worktree` of the hub: its refs, `packed-refs`,
//! config and hooks live in the hub's `.git`. A *private* sandbox is a
//! `git clone --shared --no-checkout` of the hub: it owns its refs, packed refs,
//! logs, config and hooks, and reads hub objects through `objects/info/alternates`.
//! The sandbox's `.git/config` and hooks are worker-writable, so the daemon
//! never lets git read them for an effect ([`harden_if_sandbox_command`]).

use std::path::Path;
use std::process::Command;
use uuid::Uuid;

mod plain_paths;
pub use plain_paths::{refuse_symlinked_components, refuse_symlinked_object_store};
mod hook_isolation;
#[cfg(any(test, feature = "test-seam"))]
pub use hook_isolation::with_hook_switch_for_test;
pub use hook_isolation::{
    HOOK_ISOLATION_UNPROVEN, HookSwitch, HostGitReport, TESTED_GIT_RANGE, hook_environment,
    hook_switch_of, host_git_report, is_tested_release, parse_git_release,
};
mod worker_exec;
pub use worker_exec::{
    BaseEnv, DISARM_REFUSED_COUNT, ProbeBounds, WorkerExecGuard, disarm_worker_exec,
    disarm_worker_exec_with, install_daemon_probe_hook, plan_worker_exec_disarm,
};

/// The residual a linked sandbox keeps: its git store is the hub's.
pub const RESIDUAL_SHARED_GIT_STORE: &str = "shared_git_store";

/// Hub ref pinning the allocated source of one private sandbox, so hub `gc`
/// keeps the objects the sandbox's alternates need.
#[must_use]
pub fn source_pin_ref(id: Uuid) -> String {
    format!("refs/seed/sources/{id}")
}

/// Hub ref holding the last source ingested from one private sandbox.
#[must_use]
pub fn ingest_ref(id: Uuid) -> String {
    format!("refs/seed/ingest/{id}")
}

/// How a sandbox keeps its git state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxLayout {
    /// `.git` is a directory the sandbox owns (clone with alternates).
    Private,
    /// `.git` is a file naming a worktree admin directory in the hub.
    Linked,
}

/// #7936: how much of the tree a private sandbox checks out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SandboxTreeScope {
    #[default]
    Full,
    WithoutThoughts,
}

// Format: one gitignore-style sparse-checkout pattern per line (#7936).
// runtime-input: not-read
pub const WITHOUT_THOUGHTS_PATTERNS: &str =
    // runtime-input: not-read
    "/*\n!/thoughts/\n/thoughts/shared/reference/\n/thoughts/shared/verification/\n";

const THOUGHTS_PREFIX: &str = "thoughts/";
// runtime-input: not-read
const THOUGHTS_KEPT_PREFIXES: [&str; 2] = [
    // runtime-input: not-read
    "thoughts/shared/reference/",
    // runtime-input: not-read
    "thoughts/shared/verification/",
];

// #7936: the left-out set of the WithoutThoughts scope, for a `/`-separated repository path.
#[must_use]
pub fn left_out_of_without_thoughts(path: &str) -> bool {
    path.starts_with(THOUGHTS_PREFIX)
        && !THOUGHTS_KEPT_PREFIXES
            .iter()
            .any(|kept| path.starts_with(kept))
}

pub fn write_without_thoughts_patterns(root: &Path, keep: &[String]) -> std::io::Result<()> {
    let info = root.join(".git/info");
    std::fs::create_dir_all(&info)?;
    let mut patterns = WITHOUT_THOUGHTS_PATTERNS.to_owned();
    for path in keep {
        patterns.push('/');
        patterns.push_str(path);
        patterns.push('\n');
    }
    std::fs::write(info.join("sparse-checkout"), patterns)
}

// Format: an extended regex for `git grep -hoE`.
// runtime-input: not-read
pub const THOUGHTS_PATH_GREP_PATTERN: &str = "thoughts/[A-Za-z0-9_./-]+";

const MAX_COMPILE_TIME_THOUGHTS_PATHS: usize = 256;

// #8373: the `thoughts/` file paths a Rust source names (an `include_str!` input is read at compile time), from `git grep -ho` lines.
#[must_use]
pub fn compile_time_thoughts_paths(grep_lines: &str) -> Vec<String> {
    let mut paths: Vec<String> = grep_lines
        .lines()
        .map(|line| line.trim_end_matches('.'))
        .filter(|path| left_out_of_without_thoughts(path))
        .filter(|path| {
            let mut parts = path.split('/');
            parts
                .clone()
                .all(|part| !part.is_empty() && part != "." && part != "..")
                && parts.next_back().is_some_and(|name| name.contains('.'))
        })
        .map(str::to_owned)
        .collect();
    paths.sort();
    paths.dedup();
    paths.truncate(MAX_COMPILE_TIME_THOUGHTS_PATHS);
    paths
}

// #7936: a skip-worktree tag hides no edit when its path is a declared sparse path that is absent.
#[must_use]
pub fn index_tag_hides_edit(tag: u8, root: Option<&Path>, path: &[u8]) -> bool {
    let hole = tag == b'S'
        && matches!((root, std::str::from_utf8(path)), (Some(root), Ok(path))
            if left_out_of_without_thoughts(path)
                && std::fs::symlink_metadata(root.join(path))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound));
    tag.is_ascii_lowercase() || (tag == b'S' && !hole)
}

impl SandboxLayout {
    /// The residual this layout reports, if any.
    #[must_use]
    pub const fn residual(self) -> Option<&'static str> {
        match self {
            Self::Private => None,
            Self::Linked => Some(RESIDUAL_SHARED_GIT_STORE),
        }
    }
}

/// The layout of the sandbox at `root`, read without following symlinks.
#[must_use]
pub fn layout_of(root: &Path) -> Option<SandboxLayout> {
    let kind = std::fs::symlink_metadata(root.join(".git"))
        .ok()?
        .file_type();
    match (kind.is_dir(), kind.is_file()) {
        (true, _) => Some(SandboxLayout::Private),
        (_, true) => Some(SandboxLayout::Linked),
        _ => None,
    }
}

const SAFE_GIT_CONFIG: &[(&str, &str)] = &[
    ("core.fsmonitor", "false"),
    ("core.hooksPath", "/dev/null"),
    ("core.alternateRefsCommand", "true"),
    ("core.untrackedCache", "false"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("fetch.writeCommitGraph", "false"),
    ("protocol.ext.allow", "never"),
    ("uploadpack.allowAnySHA1InWant", "true"),
    ("submodule.recurse", "false"),
    ("fetch.recurseSubmodules", "false"),
    ("push.recurseSubmodules", "no"),
    ("diff.submodule", "short"),
];

// #8570: githooks(5) events; `hook.<event>.enabled=false` stops every config-defined hook for the event, whatever its name, and from git 2.98 the core.hooksPath hook too (#9488).
const HOOK_EVENTS: &[&str] = &[
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "receive-report",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "reference-transaction",
    "push-to-checkout",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
];

/// The ssh command a hardened git command runs for an ssh remote: one the
/// daemon's own environment or user/system config names, never the sandbox's.
///
/// `core.sshCommand` in the sandbox's `.git/config` is worker-writable, so it
/// must not run; but the hub remote is `ssh`, and forcing the key to `false`
/// made every daemon-side `git fetch origin` in a sandbox exit 128 silently
/// (`when.sha_on_rolling` never fired, #7172). The `GIT_SSH_COMMAND`
/// environment variable outranks every config scope, so pinning it to the
/// daemon's value keeps ssh working and keeps a planted key from running.
/// Order: the command's own `GIT_SSH_COMMAND`, the daemon's, the daemon user's
/// global then system `core.sshCommand`, `GIT_SSH`, then plain `ssh`.
fn trusted_ssh_command(command: &Command) -> String {
    let own = command
        .get_envs()
        .find(|(key, _)| *key == "GIT_SSH_COMMAND")
        .map(|(_, value)| value.and_then(|v| v.to_str()).map(str::to_owned));
    if let Some(own) = own {
        // An explicit removal (`None`) or non-UTF-8 value falls back to `ssh`.
        return own
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "ssh".into());
    }
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(forced) = SSH_FOR_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return forced;
    }
    static DAEMON: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DAEMON.get_or_init(daemon_ssh_command).clone()
}

#[cfg(any(test, feature = "test-seam"))]
static SSH_FOR_TEST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
#[cfg(any(test, feature = "test-seam"))]
static SSH_FOR_TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Holds the daemon's ssh command at the value given to [`daemon_ssh_for_test`]
/// until dropped.
#[cfg(any(test, feature = "test-seam"))]
pub struct DaemonSshForTest {
    _serial: std::sync::MutexGuard<'static, ()>,
}

#[cfg(any(test, feature = "test-seam"))]
impl Drop for DaemonSshForTest {
    fn drop(&mut self) {
        *SSH_FOR_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// Make the daemon's ssh command answer `command` in this process while the
/// returned guard lives, standing in for the daemon's `GIT_SSH_COMMAND`
/// without mutating the environment. Holders serialise on one lock.
#[cfg(any(test, feature = "test-seam"))]
#[must_use]
pub fn daemon_ssh_for_test(command: &str) -> DaemonSshForTest {
    let serial = SSH_FOR_TEST_SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *SSH_FOR_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(command.to_owned());
    DaemonSshForTest { _serial: serial }
}

// #8570: the cold cache fill can run on a queue or project_files path; a hung git falls back like a failed one.
const SSH_CONFIG_PROBE_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

fn configured_ssh_command(git: &std::ffi::OsStr, deadline: std::time::Instant) -> Option<String> {
    ["--global", "--system"].into_iter().find_map(|scope| {
        let mut probe = Command::new(git);
        probe
            .args([
                "config",
                scope,
                "--show-origin",
                "-z",
                "--get",
                "core.sshCommand",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let bytes = worker_exec::run_probe(probe, Some(deadline)).ok()?;
        let text = std::str::from_utf8(&bytes).ok()?;
        let (origin, value) = text.trim_end_matches('\0').split_once('\0')?;
        let value = value.trim();
        (worker_exec::trusted_origin("global", origin) && !value.is_empty())
            .then(|| value.to_owned())
    })
}

fn daemon_ssh_command() -> String {
    if let Some(inherited) = rsi_common::identity::env_var("GIT_SSH_COMMAND")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        return inherited;
    }
    let deadline = std::time::Instant::now() + SSH_CONFIG_PROBE_BOUND;
    if let Some(configured) = configured_ssh_command(std::ffi::OsStr::new("git"), deadline) {
        return configured;
    }
    match rsi_common::identity::env_var("GIT_SSH") {
        // `GIT_SSH_COMMAND` runs through the shell; quote the program path.
        Ok(program) if !program.trim().is_empty() => {
            format!("'{}'", program.replace('\'', "'\\''"))
        }
        _ => "ssh".into(),
    }
}

/// Force [`SAFE_GIT_CONFIG`] on `command` through `GIT_CONFIG_COUNT`, and pin
/// the ssh transport to the daemon's own ([`trusted_ssh_command`]).
// #7809: pager, editor and proxy are pinned by environment, which outranks every config scope.
pub fn harden_command(command: &mut Command) {
    let _refused_and_poisoned = harden_command_checked(command);
}

/// # Errors
/// The command names a trusted hooks directory the running git cannot keep apart from configured hooks, or carries a malformed `sandbox-exec` wrapper; `command` is then left so git refuses to run.
pub fn harden_command_checked(command: &mut Command) -> Result<(), String> {
    if matches!(
        unwrap_sandbox_exec(command),
        SandboxExecUnwrap::MalformedSandboxExec
    ) {
        return Err(poison_malformed_sandbox_exec(command));
    }
    pin_command_environment(command);
    hook_isolation::trusted_hooks_isolated(command).map_err(|why| {
        command.env("GIT_CONFIG_COUNT", DISARM_REFUSED_COUNT);
        tracing::warn!(%why, "daemon git refused: its hooks cannot be isolated on this git");
        why
    })
}

fn pin_command_environment(command: &mut Command) {
    let ssh = trusted_ssh_command(command);
    command.env("GIT_SSH_COMMAND", ssh);
    let refused = command.get_envs().any(|(key, value)| {
        key == "GIT_CONFIG_COUNT" && value == Some(std::ffi::OsStr::new(DISARM_REFUSED_COUNT))
    });
    if !refused {
        let mut entries = worker_exec::configured_entries(command);
        entries.extend(
            SAFE_GIT_CONFIG
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
        );
        entries.extend(
            HOOK_EVENTS
                .iter()
                .map(|event| (format!("hook.{event}.enabled"), "false".to_owned())),
        );
        worker_exec::set_config_entries(command, &entries);
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_EDITOR", ":")
        .env("GIT_SEQUENCE_EDITOR", ":")
        .env("GIT_PROXY_COMMAND", "")
        .env_remove("GIT_EXTERNAL_DIFF");
}

// #7809: harden_command plus every exec key the tree's own config names; call it last, right before spawn.
pub fn harden_worker_tree_command(command: &mut Command) {
    if harden_command_checked(command).is_ok() {
        let _refused_and_poisoned = disarm_worker_exec(command);
    }
}

// #7823: `worktree remove` starts `git status` in the linked tree, which reads that tree's own config.
/// # Errors
/// The linked tree's config cannot be listed in full; `command` is then left so git refuses to run.
pub fn harden_linked_worktree_removal(command: &mut Command, root: &Path) -> Result<(), String> {
    harden_command_checked(command)?;
    disarm_worker_exec_with(command, ProbeBounds::DAEMON_UNBOUNDED, |probe| {
        probe
            .current_dir(root)
            .env("GIT_DIR", root.join(".git"))
            .env("GIT_WORK_TREE", root);
    })
}

// #1620: three-way Seatbelt unwrap distinguishes unwrapped commands from malformed sandbox-exec wrappers so callers fail closed.
#[derive(Debug)]
pub enum SandboxExecUnwrap<'a> {
    Unwrapped,
    Wrapped {
        program: &'a std::ffi::OsStr,
        args: std::process::CommandArgs<'a>,
    },
    MalformedSandboxExec,
}

const MALFORMED_SANDBOX_EXEC: &str =
    "malformed sandbox-exec wrapper: expected -p <profile> -- <program>";

fn is_sandbox_exec_program(program: &std::ffi::OsStr) -> bool {
    program == std::ffi::OsStr::new("/usr/bin/sandbox-exec")
        || Path::new(program).file_name() == Some(std::ffi::OsStr::new("sandbox-exec"))
}

fn poison_malformed_sandbox_exec(command: &mut Command) -> String {
    command.env("GIT_CONFIG_COUNT", DISARM_REFUSED_COUNT);
    tracing::warn!(
        program = %command.get_program().to_string_lossy(),
        "daemon git refused: malformed sandbox-exec wrapper"
    );
    MALFORMED_SANDBOX_EXEC.to_owned()
}

// #1620: Seatbelt wraps git as `sandbox-exec -p <profile> -- <git> <args...>`; share one fail-closed unwrapper across scans.
#[must_use]
pub fn unwrap_sandbox_exec(command: &Command) -> SandboxExecUnwrap<'_> {
    if !is_sandbox_exec_program(command.get_program()) {
        return SandboxExecUnwrap::Unwrapped;
    }
    let mut args = command.get_args();
    if args.next() != Some(std::ffi::OsStr::new("-p")) {
        return SandboxExecUnwrap::MalformedSandboxExec;
    }
    let Some(profile) = args.next() else {
        return SandboxExecUnwrap::MalformedSandboxExec;
    };
    if profile.is_empty() || args.next() != Some(std::ffi::OsStr::new("--")) {
        return SandboxExecUnwrap::MalformedSandboxExec;
    }
    let Some(program) = args.next() else {
        return SandboxExecUnwrap::MalformedSandboxExec;
    };
    if program.is_empty() {
        return SandboxExecUnwrap::MalformedSandboxExec;
    }
    SandboxExecUnwrap::Wrapped { program, args }
}

pub(super) fn unwrap_command(
    command: &Command,
) -> Result<(&std::ffi::OsStr, std::process::CommandArgs<'_>), String> {
    match unwrap_sandbox_exec(command) {
        SandboxExecUnwrap::Unwrapped => Ok((command.get_program(), command.get_args())),
        SandboxExecUnwrap::Wrapped { program, args } => Ok((program, args)),
        SandboxExecUnwrap::MalformedSandboxExec => Err(MALFORMED_SANDBOX_EXEC.to_owned()),
    }
}

fn names_sandbox(value: &std::ffi::OsStr) -> bool {
    let text = value.to_string_lossy();
    let path = text.split_once('=').map_or(text.as_ref(), |(_, path)| path);
    is_sandbox_path(Path::new(path))
}

fn targets_sandbox(command: &Command) -> bool {
    if command.get_current_dir().is_some_and(is_sandbox_path) {
        return true;
    }
    if command.get_envs().any(|(key, value)| {
        (key == "GIT_DIR" || key == "GIT_WORK_TREE")
            && value.is_some_and(|value| is_sandbox_path(Path::new(value)))
    }) {
        return true;
    }
    let Ok((_, mut args)) = unwrap_command(command) else {
        return true;
    };
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "-C" | "--git-dir" | "--work-tree" => {
                if args
                    .next()
                    .is_some_and(|path| is_sandbox_path(Path::new(path)))
                {
                    return true;
                }
            }
            "-c" | "--namespace" | "--config-env" => drop(args.next()),
            option if option.starts_with("--git-dir=") || option.starts_with("--work-tree=") => {
                if names_sandbox(arg) {
                    return true;
                }
            }
            option if option.starts_with('-') => {}
            _ => return false,
        }
    }
    false
}

/// Test support: a forged `objects/info/commit-graph` (hub #7352), shared by
/// the ancestry-probe tests of every daemon-family crate.
#[cfg(any(test, feature = "test-seam"))]
pub mod forged_commit_graph;

/// Test support: the worker-built fake hub of review #7444 (hub #7445),
/// shared by the hostile tests of every hub-ingest caller.
#[cfg(any(test, feature = "test-seam"))]
pub mod fake_hub;

/// Silences the deprecation hint git prints on every call once
/// `GIT_GRAFT_FILE` is set.
const GRAFT_ADVICE_ARGS: [&str; 2] = ["-c", "advice.graftFileDeprecated=false"];

/// The global option that makes an ancestry answer come from the commits
/// themselves: a worker-written `objects/info/commit-graph` otherwise answers
/// `merge-base --is-ancestor` (and any walk) without reading them (hub #7352).
/// It also turns off the graph's acceleration, which costs ten times or more
/// on a deep walk (#7380), so it belongs on proofs only.
pub const ANCESTRY_PROOF_ARGS: [&str; 2] = ["-c", "core.commitGraph=false"];

/// Keep `command` off the two object-graph overrides a repository can carry in
/// files: `refs/replace` (`GIT_NO_REPLACE_OBJECTS`) and `info/grafts`
/// (`GIT_GRAFT_FILE=/dev/null`, with its hint silenced). Costs nothing, so
/// every daemon-side read of a sandbox repository uses at least this; a
/// display value (the git-state badge) uses only this. Call it before adding
/// the subcommand: the advice option is a global option.
pub fn harden_object_graph(command: &mut Command) {
    command
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .args(GRAFT_ADVICE_ARGS);
}

/// [`harden_object_graph`] plus [`ANCESTRY_PROOF_ARGS`]: the one hardening for
/// every daemon git call whose answer is an ancestry or custody decision
/// (settlement proofs, startup custody, publish-source descendancy, topology
/// repair and evidence checks, #7380). A forged replace ref, graft or
/// commit-graph in a worker-writable repository cannot make it pass. Call it
/// before adding the subcommand: both are global options.
pub fn harden_ancestry(command: &mut Command) {
    harden_object_graph(command);
    command.args(ANCESTRY_PROOF_ARGS);
}

/// Whether `command` carries [`harden_ancestry`] (both environment overrides
/// and the commit-graph switch). Tests pin which builder a call site uses
/// with it.
#[must_use]
pub fn is_ancestry_hardened(command: &Command) -> bool {
    let env_is = |name: &str, value: &str| {
        command
            .get_envs()
            .any(|(key, set)| key == name && set == Some(std::ffi::OsStr::new(value)))
    };
    let Ok((_, args)) = unwrap_command(command) else {
        return false;
    };
    let args: Vec<_> = args.collect();
    env_is("GIT_NO_REPLACE_OBJECTS", "1")
        && env_is("GIT_GRAFT_FILE", "/dev/null")
        && args
            .windows(2)
            .any(|pair| pair[0] == "-c" && pair[1] == ANCESTRY_PROOF_ARGS[1])
}

/// Sandbox roots are named by a lowercase hyphenated UUID, so a path with such
/// a component belongs to a sandbox whatever shape its `.git` has now. The
/// sandbox cannot rename its own root, so unlike a marker inside the repository
/// this cannot be unset by the worker.
#[must_use]
pub fn is_sandbox_path(path: &Path) -> bool {
    path.components().any(|component| {
        component.as_os_str().to_str().is_some_and(|name| {
            name.len() == 36 && name == name.to_ascii_lowercase() && Uuid::parse_str(name).is_ok()
        })
    })
}

/// Hub #7188 B1: the file inside a git directory that sends git to another
/// repository, if one is there. A `commondir` file makes git read refs and
/// objects (and write refs) in the directory it names, and a `gitdir` file is
/// a linked worktree's back-pointer; neither belongs in a repository's own
/// `.git` directory, and both are worker-writable in a private sandbox. Git
/// pinned with `GIT_COMMON_DIR` ignores `commondir`, but a local transport
/// (`git fetch <root>/.git`) clears that variable for its `upload-pack`, so the
/// daemon refuses such a directory outright before any git runs in it.
#[must_use]
pub fn git_dir_redirect(git_dir: &Path) -> Option<&'static str> {
    ["commondir", "gitdir"]
        .into_iter()
        .find(|name| std::fs::symlink_metadata(git_dir.join(name)).is_ok())
}

/// The sandbox id named by a root's final component.
#[must_use]
pub fn root_id(root: &Path) -> Option<Uuid> {
    let name = root.file_name()?.to_str()?;
    (name == name.to_ascii_lowercase())
        .then(|| Uuid::parse_str(name).ok())
        .flatten()
}

// #7809: a sandbox is named by cwd, -C, --git-dir, --work-tree, GIT_DIR or GIT_WORK_TREE; hub-run `worktree` keeps the hub's hooks.
pub fn harden_if_sandbox_command(command: &mut Command) {
    let _refused_and_poisoned =
        harden_if_sandbox_command_within(command, ProbeBounds::DAEMON_UNBOUNDED);
}

/// # Errors
/// The command carries a malformed `sandbox-exec` wrapper, or targets a sandbox and its config probe failed or outran `bounds.deadline`; `command` is then left so git refuses to run.
pub fn harden_if_sandbox_command_within(
    command: &mut Command,
    bounds: ProbeBounds,
) -> Result<(), String> {
    let is_git = match unwrap_sandbox_exec(command) {
        SandboxExecUnwrap::Wrapped { program, .. } => {
            Path::new(program).file_name() == Some(std::ffi::OsStr::new("git"))
        }
        SandboxExecUnwrap::Unwrapped => command.get_program() == "git",
        SandboxExecUnwrap::MalformedSandboxExec => {
            return Err(poison_malformed_sandbox_exec(command));
        }
    };
    if is_git && targets_sandbox(command) {
        harden_command_checked(command)?;
        return disarm_worker_exec_with(command, bounds, |_| {});
    }
    Ok(())
}

/// The one object directory the private sandbox at `root` names in its
/// alternates, canonical. Read through the bounded no-follow reader (#7380,
/// #7394): a symlink, FIFO or device swapped in is refused at the open, never
/// read through, and the file is capped.
fn alternate_objects(root: &Path) -> Option<std::path::PathBuf> {
    let path = root.join(".git/objects/info/alternates");
    let text = crate::bounded_read::read_text_bounded_nofollow(&path, 16 * 1024).ok()?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let (Some(first), None) = (lines.next(), lines.next()) else {
        return None;
    };
    // Git resolves a relative line against `<root>/.git/objects`, but the
    // daemon's canonicalize resolves it against its own working directory: the
    // two can name different stores. The daemon writes an absolute path, so
    // anything else is not its own alternates file.
    let first = Path::new(first.trim());
    first
        .is_absolute()
        .then(|| std::fs::canonicalize(first).ok())
        .flatten()
}

/// Whether the private sandbox at `root` reads exactly the hub object store
/// `hub_objects` through its alternates: the identity proof a private root has
/// in place of a hub worktree registration.
#[must_use]
pub fn alternates_name_origin(root: &Path, hub_objects: &Path) -> bool {
    match (alternate_objects(root), std::fs::canonicalize(hub_objects)) {
        (Some(named), Ok(hub)) => named == hub,
        _ => false,
    }
}

/// The hub working tree whose object store (`<hub>/.git/objects`) the private
/// sandbox at `root` reads. The alternates file is worker-writable, so a caller
/// proves the answer against the hub's own `refs/seed/sources/<id>` pin.
#[must_use]
pub fn hub_of_private(root: &Path) -> Option<std::path::PathBuf> {
    let objects = alternate_objects(root)?;
    let git_dir = objects.parent()?;
    (objects.file_name()? == "objects" && git_dir.file_name()? == ".git")
        .then(|| git_dir.parent().map(Path::to_path_buf))
        .flatten()
}

/// The largest hub `packed-refs` the hub-pin proof reads (#7394). The file
/// lists every ref of the hub (about 641 KB on the RSI hub today); anything
/// past this cap is not trusted as a proof, so the loose pin is the only way in.
pub const HUB_PACKED_REFS_CAP: u64 = 8 * 1024 * 1024;

/// Whether `common` has the shape of a private sandbox's repository: a real
/// `.git` directory directly under a UUID-named sandbox root (#7172). Shape
/// only: whether its alternates prove a hub is [`private_sandbox_hub_objects`].
#[must_use]
pub fn is_private_sandbox_common(common: &Path) -> bool {
    common.file_name().is_some_and(|name| name == ".git")
        && common.parent().and_then(root_id).is_some()
        && std::fs::symlink_metadata(common).is_ok_and(|meta| meta.is_dir())
}

/// The hub object store a private sandbox's alternates may name, when the
/// repository `common` (`<root>/.git`) is a private sandbox the daemon made
/// (hub #7187, F1 and review finding 1): the alternates are one absolute line
/// naming `<hub>/.git/objects`, and that hub holds the `refs/seed/sources/<id>`
/// pin the daemon wrote for exactly this sandbox's id; a file that names any
/// other store, or a hub without the pin, is `None`.
///
/// The hub is the directory the worker-writable alternates name, so this is a
/// structural proof only: a worker can build a fake hub holding a loose pin
/// (#7394). A caller that keys trust to the hub also checks it against the
/// project's canonical repository (`origin_pin` requires the daemon's own
/// origin pin of that hub; `AgentPublishSource` compares the custody row's
/// repository). The hub's `packed-refs` is read bounded and non-blocking, so a
/// fake hub whose `packed-refs` is `/dev/zero` or a FIFO is `None`, never a
/// stuck or exhausted daemon.
#[must_use]
pub fn private_sandbox_hub_objects(common: &Path) -> Option<std::path::PathBuf> {
    if !is_private_sandbox_common(common) {
        return None;
    }
    let root = common.parent()?;
    let id = root_id(root)?;
    let hub = hub_of_private(root)?;
    let objects = alternate_objects(root)?;
    let pin = source_pin_ref(id);
    let git_dir = hub.join(".git");
    let loose =
        std::fs::symlink_metadata(git_dir.join(&pin)).is_ok_and(|meta| meta.file_type().is_file());
    let packed = || {
        crate::bounded_read::read_text_bounded_nofollow(
            &git_dir.join("packed-refs"),
            HUB_PACKED_REFS_CAP,
        )
        .is_ok_and(|text| {
            text.lines()
                .any(|line| line.split_once(' ').is_some_and(|(_, name)| name == pin))
        })
    };
    (loose || packed()).then_some(objects)
}

/// The layout a daemon allocation uses for a new sandbox. Production always
/// allocates private. Test builds default to linked so the settlement suites
/// that exercise hub worktree registrations keep their fixtures; a test of the
/// private layout asks for it on its own thread ([`with_default_layout_for_test`]).
#[must_use]
pub fn default_layout() -> SandboxLayout {
    #[cfg(any(test, feature = "test-seam"))]
    {
        TEST_LAYOUT.with(std::cell::Cell::get)
    }
    #[cfg(not(any(test, feature = "test-seam")))]
    {
        SandboxLayout::Private
    }
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static TEST_LAYOUT: std::cell::Cell<SandboxLayout> =
        const { std::cell::Cell::new(SandboxLayout::Linked) };
}

/// Run `f` with [`default_layout`] answering `layout` on this thread.
#[cfg(any(test, feature = "test-seam"))]
pub fn with_default_layout_for_test<T>(layout: SandboxLayout, f: impl FnOnce() -> T) -> T {
    let previous = TEST_LAYOUT.with(|cell| cell.replace(layout));
    let result = f();
    TEST_LAYOUT.with(|cell| cell.set(previous));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sparse_patterns_keep_exactly_the_kept_prefixes() {
        let kept: Vec<String> = WITHOUT_THOUGHTS_PATTERNS
            .lines()
            .filter(|line| line.starts_with("/thoughts/"))
            .map(|line| line.trim_start_matches('/').to_owned())
            .collect();
        assert_eq!(kept, THOUGHTS_KEPT_PREFIXES);
    }

    #[test]
    fn reference_paths_crate_constants_read_are_kept_by_the_without_thoughts_scope() {
        let named = [
            "docs/reference/2026-09-03-codex-context-capability-acceptance.md",
            "docs/reference/model-invocation-registry.md",
        ];
        let left_out: Vec<_> = named
            .iter()
            .filter(|literal| left_out_of_without_thoughts(literal))
            .collect();
        assert!(
            left_out.is_empty(),
            "keep these paths in WITHOUT_THOUGHTS_PATTERNS: {left_out:?}"
        );
    }

    #[test]
    fn the_without_thoughts_scope_keeps_the_verification_and_reference_trees() {
        assert!(!left_out_of_without_thoughts(
            // runtime-input: not-read
            "thoughts/shared/verification/fixture.md"
        ));
        assert!(!left_out_of_without_thoughts(
            // runtime-input: not-read
            "thoughts/shared/reference/fixture.md"
        ));
        // runtime-input: not-read
        assert!(left_out_of_without_thoughts("thoughts/shared/plans/x.md"));
    }

    #[test]
    fn compile_time_thoughts_paths_keeps_only_left_out_file_paths_8373() {
        let lines = "thoughts/shared/research/2026-10-23-lora-manifest.md\n\
                     thoughts/shared/research/2026-10-23-lora-manifest.md\n\
                     thoughts/shared/reference/r.md\n\
                     thoughts/shared/research/\n\
                     thoughts/shared/research\n\
                     thoughts/../etc/passwd\n\
                     thoughts/plans/p.md.\n";
        assert_eq!(
            compile_time_thoughts_paths(lines),
            [
                "thoughts/plans/p.md",
                "thoughts/shared/research/2026-10-23-lora-manifest.md"
            ]
        );
    }

    #[test]
    fn the_patterns_file_lists_each_kept_thoughts_path_after_the_exclusion_8373() {
        let root = tempfile::tempdir().unwrap();
        let keep = vec!["thoughts/shared/research/x.md".to_owned()];
        write_without_thoughts_patterns(root.path(), &keep).unwrap();
        let written =
            std::fs::read_to_string(root.path().join(".git/info/sparse-checkout")).unwrap();
        assert!(written.starts_with(WITHOUT_THOUGHTS_PATTERNS), "{written}");
        assert!(
            written.ends_with("/thoughts/shared/research/x.md\n"),
            "{written}"
        );
    }

    #[test]
    fn ancestry_hardening_adds_the_commit_graph_switch_and_object_graph_does_not() {
        let mut proof = Command::new("git");
        harden_ancestry(&mut proof);
        proof.args(["merge-base", "--is-ancestor", "a", "b"]);
        assert!(is_ancestry_hardened(&proof));
        let args: Vec<_> = proof.get_args().collect();
        assert_eq!(
            args[..6],
            [
                "-c",
                "advice.graftFileDeprecated=false",
                "-c",
                "core.commitGraph=false",
                "merge-base",
                "--is-ancestor"
            ]
        );

        let mut advisory = Command::new("git");
        harden_object_graph(&mut advisory);
        assert!(!is_ancestry_hardened(&advisory));
        assert!(advisory.get_envs().any(|(key, value)| {
            key == "GIT_NO_REPLACE_OBJECTS" && value == Some(std::ffi::OsStr::new("1"))
        }));
        assert!(advisory.get_envs().any(|(key, value)| {
            key == "GIT_GRAFT_FILE" && value == Some(std::ffi::OsStr::new("/dev/null"))
        }));
    }

    #[test]
    fn sandbox_paths_are_recognised_by_their_uuid_component() {
        assert!(is_sandbox_path(Path::new(
            "/home/x/.rsi/sandboxes/3e58f395-b2ca-50a4-a9a4-353b2f5c627e/crates"
        )));
        assert!(!is_sandbox_path(Path::new("/home/x/rsi")));
        assert!(!is_sandbox_path(Path::new(
            "/x/3E58F395-B2CA-50A4-A9A4-353B2F5C627E"
        )));
        let mut command = Command::new("git");
        command.args(["-C", "/x/3e58f395-b2ca-50a4-a9a4-353b2f5c627e", "status"]);
        harden_if_sandbox_command(&mut command);
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "GIT_CONFIG_COUNT" && value.is_some())
        );
        let mut hub = Command::new("git");
        hub.args(["-C", "/x/hub", "status"]);
        harden_if_sandbox_command(&mut hub);
        assert!(hub.get_envs().all(|(key, _)| key != "GIT_CONFIG_COUNT"));
    }

    #[cfg(unix)]
    fn executable_script(dir: &Path, name: &str, marker: &Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho {name} >> {}\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A sandbox-named repository whose origin is an ssh remote and whose own
    /// config plants `core.sshCommand`; returns (root, tools dir, markers).
    #[cfg(unix)]
    fn ssh_origin_sandbox(
        temp: &Path,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = temp.join("3e58f395-b2ca-50a4-a9a4-353b2f5c627e");
        let tools = temp.join("tools");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        let markers = temp.join("markers");
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "ssh://git@hub.invalid/rsi.git"]);
        let planted = executable_script(&tools, "planted", &markers);
        git(&["config", "core.sshCommand", &planted.display().to_string()]);
        (root, tools, markers)
    }

    fn fetch_origin(root: &Path) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(root)
            .args(["fetch", "--quiet", "origin"])
            .stdin(std::process::Stdio::null());
        command
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_fetch_in_a_sandbox_runs_the_daemons_ssh_never_the_planted_one() {
        let temp = tempfile::tempdir().unwrap();
        let (root, tools, markers) = ssh_origin_sandbox(temp.path());
        let daemon_ssh = executable_script(&tools, "daemon-ssh", &markers);
        let mut fetch = fetch_origin(&root);
        fetch.env("GIT_SSH_COMMAND", daemon_ssh.display().to_string());
        harden_if_sandbox_command(&mut fetch);
        // The remote is unreachable by design; only which ssh ran matters.
        assert!(!fetch.status().unwrap().success());
        let ran = std::fs::read_to_string(&markers).unwrap();
        // Git may run the transport more than once (an `ssh -G` variant probe
        // before the connection); every run must be the daemon's.
        assert!(!ran.trim().is_empty(), "the daemon's ssh ran");
        assert!(
            ran.lines().all(|line| line == "daemon-ssh"),
            "only the daemon's ssh ran, saw {ran:?}"
        );
        assert!(
            SAFE_GIT_CONFIG
                .iter()
                .all(|(key, _)| *key != "core.sshCommand"),
            "forcing core.sshCommand=false broke every ssh fetch (#7172)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hung_git_config_probe_yields_no_configured_ssh_within_its_bound_8570() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let git = temp.path().join("hung-git");
        std::fs::write(&git, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = std::time::Instant::now();
        let configured = configured_ssh_command(
            git.as_os_str(),
            started + std::time::Duration::from_millis(200),
        );
        assert_eq!(configured, None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the probe outran its bound: {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_trusted_global_ssh_command_is_still_read_by_the_bounded_probe_8570() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let git = temp.path().join("fake-git");
        std::fs::write(
            &git,
            "#!/bin/sh\nprintf 'file:/dev/null\\0/opt/daemon-ssh -i key\\n\\0'\n",
        )
        .unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let configured = configured_ssh_command(
            git.as_os_str(),
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        );
        assert_eq!(configured.as_deref(), Some("/opt/daemon-ssh -i key"));
    }

    #[cfg(unix)]
    #[test]
    fn a_hardened_fetch_without_an_explicit_ssh_still_resolves_ssh_and_not_false() {
        let temp = tempfile::tempdir().unwrap();
        let (root, tools, markers) = ssh_origin_sandbox(temp.path());
        // A fake `ssh` first on PATH stands for the real one; the daemon's
        // environment names no GIT_SSH_COMMAND for this child.
        executable_script(&tools, "ssh", &markers);
        let mut path = std::ffi::OsString::from(&tools);
        path.push(":");
        path.push(rsi_common::identity::env_var_os("PATH").unwrap_or_default());
        let mut fetch = fetch_origin(&root);
        fetch.env("PATH", path);
        harden_if_sandbox_command(&mut fetch);
        let command = fetch
            .get_envs()
            .find(|(key, _)| *key == "GIT_SSH_COMMAND")
            .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
            .expect("the ssh transport is pinned");
        assert_ne!(command, "false");
        if command == "ssh" {
            // No daemon-level override on this host: the PATH ssh must run.
            assert!(!fetch.status().unwrap().success());
            let ran = std::fs::read_to_string(&markers).unwrap();
            assert_eq!(ran.trim(), "ssh");
        }
    }

    #[cfg(unix)]
    #[test]
    fn alternates_name_origin_accepts_only_one_absolute_line_in_a_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let hub_objects = temp.path().join("hub/.git/objects");
        let other_objects = temp.path().join("other/.git/objects");
        std::fs::create_dir_all(&hub_objects).unwrap();
        std::fs::create_dir_all(&other_objects).unwrap();
        let root = temp.path().join("root");
        let info = root.join(".git/objects/info");
        std::fs::create_dir_all(&info).unwrap();
        let alternates = info.join("alternates");
        let write = |text: String| {
            let _ = std::fs::remove_file(&alternates);
            std::fs::write(&alternates, text).unwrap();
        };
        write(format!("{}\n", hub_objects.display()));
        assert!(alternates_name_origin(&root, &hub_objects));
        assert_eq!(
            hub_of_private(&root),
            Some(std::fs::canonicalize(temp.path().join("hub")).unwrap())
        );
        // Relative to `<root>/.git/objects`, git reads the hub; the daemon must
        // not resolve it against its own working directory instead.
        let relative = pathdiff_relative(&info.parent().unwrap().to_path_buf(), &hub_objects);
        write(format!("{relative}\n"));
        assert!(!alternates_name_origin(&root, &hub_objects));
        assert_eq!(hub_of_private(&root), None);
        write(format!(
            "{}\n{}\n",
            hub_objects.display(),
            other_objects.display()
        ));
        assert!(!alternates_name_origin(&root, &hub_objects));
        let real = temp.path().join("real-alternates");
        std::fs::write(&real, format!("{}\n", hub_objects.display())).unwrap();
        std::fs::remove_file(&alternates).unwrap();
        std::os::unix::fs::symlink(&real, &alternates).unwrap();
        assert!(!alternates_name_origin(&root, &hub_objects));
    }

    /// Hub #7394: a worker-built fake hub whose `packed-refs` is `/dev/zero`
    /// (through a symlink) or a FIFO, with no loose pin, is refused promptly:
    /// the hub-pin proof never streams or blocks. A genuine packed or loose pin
    /// is still accepted, so the bounded read keeps the real proof.
    #[cfg(unix)]
    #[test]
    fn a_fake_hubs_special_packed_refs_is_refused_promptly_7394() {
        let temp = tempfile::tempdir().unwrap();
        let id = Uuid::parse_str("5d2e6a1c-8f3b-4c7d-9e0a-1b2c3d4e5f60").unwrap();
        let root = temp.path().join(id.to_string());
        let hub = root.join("h");
        let hub_git = hub.join(".git");
        std::fs::create_dir_all(hub_git.join("objects")).unwrap();
        let info = root.join(".git/objects/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(
            info.join("alternates"),
            format!("{}\n", hub_git.join("objects").display()),
        )
        .unwrap();
        let common = root.join(".git");
        assert!(is_private_sandbox_common(&common));
        let packed = hub_git.join("packed-refs");
        let probe = |common: &Path| {
            let common = common.to_path_buf();
            crate::bounded_read::tests::promptly(move || private_sandbox_hub_objects(&common))
        };
        std::os::unix::fs::symlink("/dev/zero", &packed).unwrap();
        assert_eq!(probe(&common), None, "a /dev/zero packed-refs");
        std::fs::remove_file(&packed).unwrap();
        nix::unistd::mkfifo(
            &packed,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert_eq!(probe(&common), None, "a FIFO packed-refs");
        std::fs::remove_file(&packed).unwrap();
        let hub_objects = std::fs::canonicalize(hub_git.join("objects")).unwrap();
        std::fs::write(
            &packed,
            format!("{} {}\n", "a".repeat(40), source_pin_ref(id)),
        )
        .unwrap();
        assert_eq!(probe(&common), Some(hub_objects.clone()), "a packed pin");
        std::fs::remove_file(&packed).unwrap();
        let loose = hub_git.join(source_pin_ref(id));
        std::fs::create_dir_all(loose.parent().unwrap()).unwrap();
        std::fs::write(&loose, format!("{}\n", "a".repeat(40))).unwrap();
        assert_eq!(probe(&common), Some(hub_objects), "a loose pin");
    }

    /// `to` relative to the directory `from`, both under one tempdir.
    #[cfg(unix)]
    fn pathdiff_relative(from: &Path, to: &Path) -> String {
        let from: Vec<_> = from.components().collect();
        let to: Vec<_> = to.components().collect();
        let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
        let mut parts = vec!["..".to_owned(); from.len() - common];
        parts.extend(
            to[common..]
                .iter()
                .map(|part| part.as_os_str().to_string_lossy().into_owned()),
        );
        parts.join("/")
    }

    #[test]
    fn layout_follows_the_shape_of_dot_git_and_linked_reports_the_residual() {
        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().join("private");
        let linked = temp.path().join("linked");
        std::fs::create_dir_all(private.join(".git")).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join(".git"), "gitdir: /hub/.git/worktrees/x\n").unwrap();
        assert_eq!(layout_of(&private), Some(SandboxLayout::Private));
        assert_eq!(layout_of(&linked), Some(SandboxLayout::Linked));
        assert_eq!(layout_of(temp.path()), None);
        assert_eq!(SandboxLayout::Private.residual(), None);
        assert_eq!(
            SandboxLayout::Linked.residual(),
            Some(RESIDUAL_SHARED_GIT_STORE)
        );
    }

    #[test]
    fn unwrap_sandbox_exec_yields_the_inner_program_and_args_1620() {
        let mut wrapped = Command::new("/usr/bin/sandbox-exec");
        wrapped.args([
            "-p",
            "(version 1)(allow default)",
            "--",
            "/Library/Developer/CommandLineTools/usr/bin/git",
            "-c",
            "core.commitGraph=false",
            "status",
        ]);
        let SandboxExecUnwrap::Wrapped { program, args } = unwrap_sandbox_exec(&wrapped) else {
            panic!("expected Wrapped");
        };
        assert_eq!(program, "/Library/Developer/CommandLineTools/usr/bin/git");
        assert_eq!(
            args.collect::<Vec<_>>(),
            ["-c", "core.commitGraph=false", "status"]
        );

        for outer in [
            "/usr/bin/sandbox-exec",
            "sandbox-exec",
            "/opt/bin/sandbox-exec",
        ] {
            let mut bare = Command::new(outer);
            bare.args(["-p", "(version 1)", "--", "/usr/bin/git"]);
            let SandboxExecUnwrap::Wrapped { program, args } = unwrap_sandbox_exec(&bare) else {
                panic!("expected Wrapped for {outer}");
            };
            assert_eq!(program, "/usr/bin/git");
            assert_eq!(args.collect::<Vec<_>>(), Vec::<&std::ffi::OsStr>::new());
        }

        for (program, args) in [
            ("git", &["-p", "(version 1)", "--", "git"][..]),
            ("/usr/bin/git", &["status"]),
            ("sandbox-exec-other", &["-f", "profile.sb", "--", "git"]),
        ] {
            let mut command = Command::new(program);
            command.args(args);
            assert!(
                matches!(unwrap_sandbox_exec(&command), SandboxExecUnwrap::Unwrapped),
                "{program} {args:?}"
            );
        }

        for (program, args) in [
            ("/usr/bin/sandbox-exec", &[][..]),
            (
                "/usr/bin/sandbox-exec",
                &["-f", "profile.sb", "--", "/usr/bin/git"],
            ),
            ("sandbox-exec", &["-f", "profile.sb", "--", "/usr/bin/git"]),
            (
                "/tmp/sandbox-exec",
                &["-D", "K=V", "-p", "(version 1)", "--", "/usr/bin/git"],
            ),
            ("/usr/bin/sandbox-exec", &["-p", "", "--", "/usr/bin/git"]),
            (
                "/usr/bin/sandbox-exec",
                &["-p", "(version 1)", "/usr/bin/git"],
            ),
            ("/usr/bin/sandbox-exec", &["-p", "(version 1)", "--"]),
            ("/usr/bin/sandbox-exec", &["-p", "(version 1)", "--", ""]),
        ] {
            let mut command = Command::new(program);
            command.args(args);
            assert!(
                matches!(
                    unwrap_sandbox_exec(&command),
                    SandboxExecUnwrap::MalformedSandboxExec
                ),
                "{program} {args:?}"
            );
            assert!(targets_sandbox(&command), "{program} {args:?}");
        }

        let sandbox = "/x/3e58f395-b2ca-50a4-a9a4-353b2f5c627e";
        let mut plain = Command::new("git");
        harden_ancestry(&mut plain);
        plain.args(["-C", sandbox, "status"]);
        let mut wrapped_sandbox = Command::new("/usr/bin/sandbox-exec");
        wrapped_sandbox.args(["-p", "(version 1)", "--", "/usr/bin/git"]);
        harden_ancestry(&mut wrapped_sandbox);
        wrapped_sandbox.args(["-C", sandbox, "status"]);
        assert_eq!(targets_sandbox(&wrapped_sandbox), targets_sandbox(&plain));
        assert!(targets_sandbox(&wrapped_sandbox));
        assert_eq!(
            is_ancestry_hardened(&wrapped_sandbox),
            is_ancestry_hardened(&plain)
        );
        assert!(is_ancestry_hardened(&wrapped_sandbox));

        let mut malformed_ancestry = Command::new("/usr/bin/sandbox-exec");
        malformed_ancestry.args(["-f", "profile.sb", "--", "/usr/bin/git"]);
        harden_ancestry(&mut malformed_ancestry);
        assert!(!is_ancestry_hardened(&malformed_ancestry));

        let mut wrapped_shell = Command::new("/usr/bin/sandbox-exec");
        wrapped_shell
            .args(["-p", "(version 1)", "--", "/bin/sh", "-c", "true"])
            .current_dir(sandbox);
        assert_eq!(
            harden_if_sandbox_command_within(&mut wrapped_shell, ProbeBounds::DAEMON_UNBOUNDED),
            Ok(())
        );
        assert!(
            !wrapped_shell
                .get_envs()
                .any(|(key, _)| key == "GIT_CONFIG_COUNT")
        );
    }

    #[test]
    fn malformed_sandbox_exec_poisons_and_fails_closed_1620() {
        let is_poisoned = |command: &Command| {
            command.get_envs().any(|(key, value)| {
                key == "GIT_CONFIG_COUNT"
                    && value == Some(std::ffi::OsStr::new(DISARM_REFUSED_COUNT))
            })
        };
        let cases: &[(&str, &[&str])] = &[
            (
                "/usr/bin/sandbox-exec",
                &["-f", "profile.sb", "--", "/usr/bin/git", "status"],
            ),
            ("sandbox-exec", &["-p", "", "--", "/usr/bin/git", "status"]),
            (
                "/opt/custom/sandbox-exec",
                &["-p", "(version 1)", "/usr/bin/git", "status"],
            ),
            ("/usr/bin/sandbox-exec", &["-p", "(version 1)", "--"]),
            ("/usr/bin/sandbox-exec", &["-p", "(version 1)", "--", ""]),
        ];
        for (program, args) in cases {
            let mut within = Command::new(program);
            within.args(*args);
            let err = harden_if_sandbox_command_within(&mut within, ProbeBounds::DAEMON_UNBOUNDED)
                .unwrap_err();
            assert!(err.contains("malformed sandbox-exec"), "{err}");
            assert!(is_poisoned(&within), "{program} {args:?}");

            let mut checked = Command::new(program);
            checked.args(*args);
            let err = harden_command_checked(&mut checked).unwrap_err();
            assert!(err.contains("malformed sandbox-exec"), "{err}");
            assert!(is_poisoned(&checked), "{program} {args:?}");

            let mut removal = Command::new(program);
            removal.args(*args);
            let err = harden_linked_worktree_removal(&mut removal, Path::new("/tmp")).unwrap_err();
            assert!(err.contains("malformed sandbox-exec"), "{err}");
            assert!(is_poisoned(&removal), "{program} {args:?}");
        }
    }
}
