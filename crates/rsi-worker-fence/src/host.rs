//! Gather the inputs of a worker filesystem policy (hub #6613 slice 1).
//!
//! The policy itself is pure (`SessionFsPolicy::for_launch`); this module does
//! the I/O: it resolves the provider's environment (the command's explicit
//! variables over the daemon's own), canonicalizes every path that exists,
//! authenticates the Git roots against the custody-recorded common dir and
//! names the ssh config and known_hosts it may read; no key file is granted
//! (hub #6637: a worker publishes through `AgentPublishSource`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rsi_common::worker_fs_isolation::{
    ExtraPath, GUARD_TOOL_PUBLISHED, HostAnchors, LaunchFsInputs, RefusedGrant, SocketGrant,
    SshInputs,
};

use crate::git_roots;

/// The host half of a launch's inputs: everything that does not depend on
/// the sandbox.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostFsFacts {
    pub install_dir: Option<PathBuf>,
    pub guard_tools: Option<PathBuf>,
    // #9618: probed read-only entries and writable `.package-cache` under `$CARGO_HOME`.
    pub cargo_ro: Vec<PathBuf>,
    pub cargo_rw_files: Vec<PathBuf>,
    pub rustup_home: Option<PathBuf>,
    pub provider_config_dir: Option<PathBuf>,
    pub provider_config_dir_shared: bool,
    pub provider_binary_dirs: Vec<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
    pub gitconfig: Option<PathBuf>,
    pub git_xdg_config: Option<PathBuf>,
    pub ssh: SshInputs,
    pub messaging_socket_dir: Option<PathBuf>,
    pub daemon_rw_dirs: Vec<PathBuf>,
    /// Pathname sockets the launch keeps connecting to (hub #6636): the daemon
    /// socket (the ssh agent is never granted, hub #7188 F3).
    pub unix_sockets: Vec<SocketGrant>,
}

/// The sandbox half of a launch's inputs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxFsFacts {
    pub working_dir: PathBuf,
    pub cargo_target_dir: Option<PathBuf>,
    pub tmpdir: Option<PathBuf>,
    /// The custody-recorded Git common dir, when the sandbox is a worktree.
    pub git_common_dir: Option<PathBuf>,
    /// Daemon-owned rw directories of this launch (the detached-turn spool).
    pub daemon_rw_dirs: Vec<PathBuf>,
}

/// `path` canonicalized when it exists, else unchanged.
#[must_use]
pub fn canonical_or_same(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn existing(path: PathBuf) -> Option<PathBuf> {
    std::fs::canonicalize(&path).ok()
}

// #9618: read-only children probed under `$CARGO_HOME`; absent entries are omitted from grants.
const CARGO_RO: [&str; 6] = ["registry", "git", "bin", "config.toml", "config", "env"];

/// Gather the host half. `env` resolves a variable as the provider will see
/// it; `provider_binary` is the resolved provider executable.
#[must_use]
pub fn gather_host(
    anchors: &HostAnchors,
    env: &dyn Fn(&str) -> Option<OsString>,
    provider_binary: Option<&Path>,
) -> HostFsFacts {
    let home = &anchors.home;
    let abs = |name: &str| {
        env(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let install_dir = existing(anchors.data_dir.join("install"));
    let guard_tools = existing(anchors.data_dir.join(GUARD_TOOL_PUBLISHED));
    // #9618: probe existing `$CARGO_HOME` children without following symlinks and best-effort create missing `.package-cache`.
    let (cargo_ro, cargo_rw_files) = match abs("CARGO_HOME")
        .or_else(|| Some(home.join(".cargo")))
        .and_then(existing)
    {
        Some(cargo) => {
            let pkg_cache = cargo.join(".package-cache");
            if std::fs::symlink_metadata(&pkg_cache)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&pkg_cache);
            }
            // #9618: emit `.package-cache` only if it is a regular non-symlink file resolving to itself.
            let cargo_rw_files = if std::fs::symlink_metadata(&pkg_cache)
                .is_ok_and(|meta| meta.file_type().is_file())
                && existing(pkg_cache.clone()).as_ref() == Some(&pkg_cache)
            {
                vec![pkg_cache]
            } else {
                Vec::new()
            };
            // #9618: emit each `CARGO_RO` child only if it is a non-symlink resolving to itself.
            let cargo_ro = CARGO_RO
                .iter()
                .filter_map(|name| {
                    let candidate = cargo.join(name);
                    (std::fs::symlink_metadata(&candidate)
                        .is_ok_and(|meta| !meta.file_type().is_symlink())
                        && existing(candidate.clone()).as_ref() == Some(&candidate))
                    .then_some(candidate)
                })
                .collect();
            (cargo_ro, cargo_rw_files)
        }
        None => (Vec::new(), Vec::new()),
    };
    let rustup_home = abs("RUSTUP_HOME")
        .or_else(|| Some(home.join(".rustup")))
        .and_then(existing);
    // hub #6679: only an explicit `CLAUDE_CONFIG_DIR` is a candidate grant
    // (kept as spelled: `launch_inputs` checks it against the sandbox before
    // it is canonicalized). Without one the CLI would use the shared
    // `~/.claude` and `~/.claude.json`, which nothing grants.
    let provider_config_dir = abs("CLAUDE_CONFIG_DIR");
    let shared = provider_config_dir.is_none();
    let mut provider_binary_dirs = Vec::new();
    let skills = home.join(".agents/skills");
    if existing(skills.clone()).as_deref() == Some(skills.as_path()) {
        provider_binary_dirs.push(skills);
    }
    if let Some(binary) = provider_binary {
        if let Some(parent) = binary.parent().and_then(|dir| existing(dir.to_path_buf())) {
            provider_binary_dirs.push(parent);
        }
        if let Ok(real) = std::fs::canonicalize(binary) {
            provider_binary_dirs.extend(real.parent().map(Path::to_path_buf));
            provider_binary_dirs.extend(npm_package_grants(&real));
        }
    }
    let path_dirs = env("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute() && dir != home)
                .filter_map(existing)
                .filter(|dir| dir != home)
                .collect()
        })
        .unwrap_or_default();
    let ssh_dir = home.join(".ssh");
    // Hub #7188 N1: never granted, but named where Unix connect is not fenced.
    let agent_socket = env("SSH_AUTH_SOCK").is_some_and(|value| !value.is_empty());
    let ssh = SshInputs {
        agent_socket,
        config: existing(ssh_dir.join("config")),
        known_hosts: existing(ssh_dir.join("known_hosts")),
    };
    let messaging_socket_dir = anchors
        .xdg_runtime_dir
        .as_ref()
        .and_then(|runtime| existing(runtime.join("cc-socks")));
    HostFsFacts {
        install_dir,
        guard_tools,
        cargo_ro,
        cargo_rw_files,
        rustup_home,
        provider_config_dir,
        provider_config_dir_shared: shared,
        provider_binary_dirs,
        path_dirs,
        gitconfig: existing(home.join(".gitconfig")),
        git_xdg_config: abs("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config"))
            .join("git")
            .canonicalize()
            .ok(),
        ssh,
        messaging_socket_dir,
        // #8886: never the shared cargo-slot queue, which host runs read and a fenced worker cannot use.
        daemon_rw_dirs: Vec::new(),
        unix_sockets: unix_sockets(env),
    }
}

// #7697: an npm-installed CLI (codex.js) execs a native binary from a sibling platform package.
// #7714: only that package and its one `<name>-<platform>` sibling are granted, never the scope.
#[must_use]
pub fn npm_package_dirs(binary: &Path) -> Vec<PathBuf> {
    let components: Vec<_> = binary.components().collect();
    let Some(at) = components
        .iter()
        .rposition(|component| component.as_os_str() == "node_modules")
    else {
        return Vec::new();
    };
    let scoped = components
        .get(at + 1)
        .is_some_and(|component| component.as_os_str().to_string_lossy().starts_with('@'));
    let end = at + if scoped { 3 } else { 2 };
    if components.len() <= end {
        return Vec::new();
    }
    let package: PathBuf = components[..end].iter().collect();
    let mut dirs = vec![package.clone()];
    if let (Some(name), Some(parent), Some(platform)) = (
        package.file_name().and_then(|name| name.to_str()),
        package.parent(),
        npm_platform_suffix(),
    ) {
        dirs.push(parent.join(format!("{name}-{platform}")));
    }
    dirs
}

#[must_use]
pub fn npm_package_grants(binary: &Path) -> Vec<PathBuf> {
    npm_package_dirs(binary)
        .into_iter()
        .filter_map(|candidate| resolved_package(&candidate))
        .collect()
}

// #7714: a candidate reached through a symlink is granted only as a package directory of its own name.
fn resolved_package(candidate: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(candidate).ok()?;
    if real == candidate {
        return Some(real);
    }
    let package = real.file_name() == candidate.file_name()
        && real.join("package.json").is_file()
        && std::fs::symlink_metadata(real.join("node_modules")).is_err();
    package.then_some(real)
}

#[must_use]
pub fn npm_platform_suffix() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("windows", "x86_64") => Some("win32-x64"),
        ("windows", "aarch64") => Some("win32-arm64"),
        _ => None,
    }
}

/// The sockets a fenced tree must keep reaching (hub #6636): the daemon socket
/// (the provider's `SEED_DAEMON_SOCKET_PATH` / `SEED_SOCKET` and the daemon's own
/// default, whichever exist). The ssh agent `SSH_AUTH_SOCK` names is never
/// granted (hub #7188 F3: a worker publishes through `AgentPublishSource`, and
/// a granted agent signs with every key it holds). Only existing sockets are
/// named, as exact canonical paths.
fn unix_sockets(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<SocketGrant> {
    let abs = |name: &str| {
        env(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let daemon = [
        abs(rsi_common::identity::ENV_DAEMON_SOCKET_PATH),
        abs(rsi_common::identity::ENV_SOCKET),
        Some(rsi_common::identity::default_socket_path()),
    ];
    daemon
        .into_iter()
        .flatten()
        .filter_map(existing)
        .map(|path| SocketGrant {
            path,
            source: rsi_common::worker_fs_isolation::SOURCE_DAEMON_SOCKET.into(),
        })
        .collect()
}

/// Read-only entries of a Git common dir a linked worktree reads.
const COMMON_RO: [&str; 6] = [
    "config",
    "HEAD",
    "commondir",
    "info",
    "hooks",
    "description",
];

/// Combine both halves with the operator's extra paths. `env` resolves the
/// build-wrapper variables (`SEED_BUILD_SLOT_ROOT`, `SCCACHE_*`).
#[must_use]
pub fn launch_inputs(
    host: &HostFsFacts,
    sandbox: &SandboxFsFacts,
    env: &dyn Fn(&str) -> Option<OsString>,
    extra: &[ExtraPath],
) -> LaunchFsInputs {
    let working_dir = canonical_or_same(&sandbox.working_dir);
    let common = sandbox
        .git_common_dir
        .as_deref()
        .and_then(|common| std::fs::canonicalize(common).ok());
    let layout = git_roots::git_layout(&working_dir);
    // Hub #7225 (S3 of #6635): a private sandbox owns its git state inside its
    // working directory and reads hub objects through alternates, so nothing in
    // the hub common dir is granted writable (no `refs`, `logs`, `packed-refs`,
    // `config`, `hooks`) and only the authenticated alternate object store is
    // granted read-only. The custody common dir is ignored for it: the worker
    // can swap `.git` between shapes, and a swapped one must not reach a hub
    // grant (a forged pointer fails `git_write_roots`' authentication).
    let git_alternate_objects: Vec<PathBuf> = if layout == git_roots::GitLayout::Private {
        git_roots::private_alternate_objects(&working_dir)
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    let git_write_roots = common
        .as_deref()
        .filter(|_| layout != git_roots::GitLayout::Private)
        .map(|common| git_roots::git_write_roots(&working_dir, common))
        .unwrap_or_default();
    // Only an authenticated worktree gets the common-dir read grants.
    let (git_common_ro, git_common_rw_files) = match common.as_deref() {
        Some(common) if !git_write_roots.is_empty() => (
            COMMON_RO
                .iter()
                .filter_map(|name| existing(common.join(name)))
                .filter(|path| path.starts_with(common))
                .collect(),
            existing(common.join("packed-refs"))
                .filter(|path| path.starts_with(common))
                .into_iter()
                .collect(),
        ),
        _ => (Vec::new(), Vec::new()),
    };
    let build_write_roots = git_roots::build_write_roots(|name| env(name).map(PathBuf::from))
        .into_iter()
        .map(|path| canonical_or_same(&path))
        .collect();
    let mut refused = Vec::new();
    let mut bind = |path: &Path, source: &str| {
        sandbox_bound(
            &sandbox.working_dir,
            &working_dir,
            path,
            source,
            &mut refused,
        )
    };
    let cargo_target_dir = sandbox
        .cargo_target_dir
        .as_deref()
        .and_then(|target| bind(target, "cargo_target"));
    let tmpdir = sandbox
        .tmpdir
        .as_deref()
        .and_then(|tmpdir| bind(tmpdir, "tmpdir"));
    let provider_config_dir = host.provider_config_dir.as_deref().and_then(|dir| {
        bind(
            dir,
            rsi_common::worker_fs_isolation::SOURCE_PROVIDER_CONFIG_DIR,
        )
    });
    let mut daemon_rw_dirs = host.daemon_rw_dirs.clone();
    daemon_rw_dirs.extend(
        sandbox
            .daemon_rw_dirs
            .iter()
            .filter_map(|dir| bind(dir, "daemon_owned")),
    );
    let shared_cache_dirs = cargo_target_dir
        .as_deref()
        .and_then(|target| guard_cache_for(&working_dir, target))
        .into_iter()
        .collect();
    LaunchFsInputs {
        working_dir,
        cargo_target_dir,
        tmpdir,
        git_write_roots,
        git_common_ro,
        git_common_rw_files,
        git_alternate_objects,
        shared_git_store: layout == git_roots::GitLayout::Linked,
        build_write_roots,
        install_dir: host.install_dir.clone(),
        guard_tools: host.guard_tools.clone(),
        cargo_ro: host.cargo_ro.clone(),
        cargo_rw_files: host.cargo_rw_files.clone(),
        rustup_home: host.rustup_home.clone(),
        provider_config_dir,
        provider_config_dir_shared: host.provider_config_dir_shared,
        provider_binary_dirs: host.provider_binary_dirs.clone(),
        path_dirs: host.path_dirs.clone(),
        gitconfig: host.gitconfig.clone(),
        git_xdg_config: host.git_xdg_config.clone(),
        ssh: host.ssh.clone(),
        messaging_socket_dir: host.messaging_socket_dir.clone(),
        daemon_rw_dirs,
        shared_cache_dirs,
        refused,
        extra: extra.to_vec(),
        unix_sockets: host.unix_sockets.clone(),
    }
}

/// Bind a daemon-supplied path of this launch (hub #6679). A path inside the
/// sandbox (spelled under the raw or the canonical sandbox root) must resolve
/// to exactly that spelling re-rooted at the canonical root: the worker owns
/// the sandbox and can plant a symlink there (`.rsi-tmp -> ~/.claude`), and
/// following it would bind a grant to whatever it names. Such a path is
/// refused (recorded under `source`) instead of followed. A path outside the
/// sandbox (an external target, the turn spool) is canonicalized: its parent
/// is never worker-writable, and the renderer re-checks every bound path.
fn sandbox_bound(
    raw_root: &Path,
    canonical_root: &Path,
    path: &Path,
    source: &str,
    refused: &mut Vec<RefusedGrant>,
) -> Option<PathBuf> {
    let relative = path
        .strip_prefix(canonical_root)
        .or_else(|_| path.strip_prefix(raw_root))
        .ok();
    let Some(relative) = relative else {
        return Some(canonical_or_same(path));
    };
    let expected = canonical_root.join(relative);
    // A path not created yet resolves through its deepest existing ancestor,
    // so a symlinked parent is caught too; a symlink created later is caught
    // when the renderer binds the rule.
    let resolved = match std::fs::canonicalize(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(rsi_common::worker_fs_isolation::canonical_prefix(path))
        }
        other => other,
    };
    match resolved {
        Ok(actual) if actual == expected => Some(expected),
        Ok(actual) => {
            refused.push(RefusedGrant {
                path: path.to_path_buf(),
                source: source.to_string(),
                reason: format!(
                    "resolves to {} through a symlink inside the sandbox; a sandbox path must resolve to itself",
                    actual.display()
                ),
            });
            None
        }
        Err(error) => {
            refused.push(RefusedGrant {
                path: path.to_path_buf(),
                source: source.to_string(),
                reason: format!("cannot be resolved: {error}"),
            });
            None
        }
    }
}

/// The shared `scripts/repo-guard` tool cache an external target uses (the
/// pre-commit hook runs the guard): `<volume>/repo-guard-cache`, where the
/// volume is the target's parent, or its grandparent when that parent is the
/// daemon's `build-targets` allocation root. Mirrors `scripts/repo-guard`
/// (`cache_parent`); `None` for a target inside the sandbox or when the cache
/// does not exist yet. The cache holds content-verified guard builds every
/// worker already shares.
#[must_use]
pub fn guard_cache_for(working_dir: &Path, target: &Path) -> Option<PathBuf> {
    let target = std::fs::canonicalize(target).ok()?;
    if target.starts_with(working_dir) {
        return None;
    }
    let mut parent = target.parent()?;
    if parent
        .file_name()
        .is_some_and(|name| name == "build-targets")
    {
        parent = parent.parent()?;
    }
    let cache = parent.join("repo-guard-cache");
    let meta = std::fs::symlink_metadata(&cache).ok()?;
    meta.is_dir().then_some(cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_codex_skills_are_readable_without_granting_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap();
        let skills = home.join(".agents/skills");
        std::fs::create_dir_all(&skills).unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let facts = gather_host(&anchors, &|_| None, None);
        assert!(facts.provider_binary_dirs.contains(&skills));
        assert!(!facts.provider_binary_dirs.contains(&home));
    }

    /// Hub #7188 F3: a set `SSH_AUTH_SOCK` naming an existing path is never a
    /// socket grant (a granted agent signs with every key it holds); the
    /// daemon socket still is.
    #[test]
    fn the_ssh_agent_socket_is_never_granted() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let agent = root.join("agent.sock");
        let daemon = root.join("daemon.sock");
        std::fs::write(&agent, "").unwrap();
        std::fs::write(&daemon, "").unwrap();
        let (agent_env, daemon_env) = (agent.clone(), daemon.clone());
        let grants = unix_sockets(&move |name| {
            if name == "SSH_AUTH_SOCK" {
                Some(agent_env.clone().into_os_string())
            } else if name == rsi_common::identity::ENV_DAEMON_SOCKET_PATH {
                Some(daemon_env.clone().into_os_string())
            } else {
                None
            }
        });
        assert!(
            grants.iter().any(|grant| grant.path == daemon),
            "{grants:?}"
        );
        assert!(grants.iter().all(|grant| grant.path != agent), "{grants:?}");
        assert!(
            grants.iter().all(|grant| grant.source != "ssh_agent"),
            "{grants:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_shared_cargo_slot_queue_is_never_granted_to_a_fenced_launch() {
        use rsi_common::worker_fs_isolation::{FsAccess, SessionFsPolicy};
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap();
        let data_dir = home.join(".rsi-seed");
        let queue = data_dir.join("cargo-slot-queue");
        let sandbox = data_dir.join("sandboxes/one");
        std::fs::create_dir_all(queue.join("build/tickets")).unwrap();
        std::fs::create_dir_all(&sandbox).unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: data_dir.clone(),
            sandbox_base: data_dir.join("sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let inputs = launch_inputs(
            &gather_host(&anchors, &|_| None, None),
            &SandboxFsFacts {
                working_dir: sandbox.clone(),
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(policy.allows(&sandbox, FsAccess::Rw));
        for path in ["build/lock", "build/sequence", "build/tickets/9.1"] {
            assert!(!policy.allows(&queue.join(path), FsAccess::Ro), "{path}");
        }
    }

    #[test]
    fn the_guard_cache_follows_the_external_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let sandbox = root.join("sandbox");
        let target = root.join("volume/build-targets/rsi-build-1");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(sandbox.join("target")).unwrap();
        assert_eq!(guard_cache_for(&sandbox, &target), None, "no cache yet");
        std::fs::create_dir_all(root.join("volume/repo-guard-cache")).unwrap();
        assert_eq!(
            guard_cache_for(&sandbox, &target),
            Some(root.join("volume/repo-guard-cache"))
        );
        assert_eq!(guard_cache_for(&sandbox, &sandbox.join("target")), None);
    }

    #[test]
    fn a_plain_sandbox_gets_no_git_common_grants() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = dir.path().join("sandbox");
        let common = dir.path().join("repo/.git");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(common.join("hooks")).unwrap();
        std::fs::write(common.join("config"), "").unwrap();
        let inputs = launch_inputs(
            &HostFsFacts::default(),
            &SandboxFsFacts {
                working_dir: sandbox.clone(),
                git_common_dir: Some(common),
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        assert!(inputs.git_write_roots.is_empty());
        assert!(inputs.git_common_ro.is_empty());
        assert_eq!(inputs.working_dir, std::fs::canonicalize(sandbox).unwrap());
    }

    /// hub #6679: a sandbox-derived path that resolves through a symlink the
    /// worker planted inside its sandbox is refused, not followed; an honest
    /// one binds to its canonical spelling; the guard cache is a shared
    /// cache, not a daemon-owned dir.
    #[cfg(unix)]
    #[test]
    fn a_symlink_planted_in_the_sandbox_is_refused_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let sandbox = root.join("sandbox");
        let victim = root.join("home/.claude");
        std::fs::create_dir_all(sandbox.join("real-tmp")).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::os::unix::fs::symlink(&victim, sandbox.join(".rsi-tmp")).unwrap();
        let target = root.join("volume/build-targets/rsi-build-1");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(root.join("volume/repo-guard-cache")).unwrap();
        let host = HostFsFacts {
            provider_config_dir: Some(sandbox.join(".rsi-tmp/claude-config")),
            ..HostFsFacts::default()
        };
        let inputs = launch_inputs(
            &host,
            &SandboxFsFacts {
                working_dir: sandbox.clone(),
                tmpdir: Some(sandbox.join(".rsi-tmp")),
                cargo_target_dir: Some(target.clone()),
                daemon_rw_dirs: vec![sandbox.join("real-tmp")],
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        assert_eq!(inputs.tmpdir, None);
        assert_eq!(inputs.provider_config_dir, None);
        let refused: Vec<_> = inputs.refused.iter().map(|r| r.source.as_str()).collect();
        assert_eq!(refused, ["tmpdir", "provider_config_dir"]);
        assert!(
            inputs.refused[0].reason.contains("symlink"),
            "{:?}",
            inputs.refused
        );
        assert_eq!(inputs.daemon_rw_dirs, vec![sandbox.join("real-tmp")]);
        assert_eq!(inputs.cargo_target_dir, Some(target));
        assert_eq!(
            inputs.shared_cache_dirs,
            vec![root.join("volume/repo-guard-cache")]
        );
        let anchors = HostAnchors {
            home: root.join("home"),
            data_dir: root.join("home/.rsi-seed"),
            sandbox_base: root.join("home/.rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let policy =
            rsi_common::worker_fs_isolation::SessionFsPolicy::for_launch(&inputs, &anchors);
        assert_eq!(
            policy.required_refusal().map(|r| r.source.as_str()),
            Some("tmpdir")
        );
        assert!(!policy.allows(&victim, rsi_common::worker_fs_isolation::FsAccess::Ro));
    }

    #[test]
    fn an_npm_cli_gets_its_package_and_platform_sibling_only() {
        let platform = |dir: &str| {
            npm_platform_suffix()
                .map(|suffix| PathBuf::from(format!("{dir}-{suffix}")))
                .into_iter()
        };
        let scope = "/h/.bun/install/global/node_modules/@openai";
        let codex = npm_package_dirs(Path::new(&format!("{scope}/codex/bin/codex.js")));
        let expected: Vec<PathBuf> = std::iter::once(PathBuf::from(format!("{scope}/codex")))
            .chain(platform(&format!("{scope}/codex")))
            .collect();
        assert_eq!(codex, expected);
        assert!(!codex.contains(&PathBuf::from(scope)));
        let tool = npm_package_dirs(Path::new("/usr/lib/node_modules/tool/bin/tool.js"));
        assert_eq!(tool[0], PathBuf::from("/usr/lib/node_modules/tool"));
        assert!(npm_package_dirs(Path::new("/usr/lib/node_modules/@openai/codex")).is_empty());
        assert!(npm_package_dirs(Path::new("/h/.local/share/claude/versions/2.1.0")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_platform_sibling_never_widens_the_npm_grant() {
        let Some(suffix) = npm_platform_suffix() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let scope = root.join("npm/lib/node_modules/@openai");
        let codex = scope.join("codex");
        std::fs::create_dir_all(codex.join("bin")).unwrap();
        std::fs::write(codex.join("package.json"), "{}").unwrap();
        std::fs::write(codex.join("bin/codex.js"), "").unwrap();
        std::fs::create_dir_all(scope.join("other")).unwrap();
        let other = scope.join("other/secret.js");
        std::fs::write(&other, "").unwrap();
        let sibling = scope.join(format!("codex-{suffix}"));
        let sandbox = root.join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let anchors = HostAnchors {
            home: root.join("home"),
            data_dir: root.join("home/.rsi-seed"),
            sandbox_base: root.join("home/.rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let policy_for = |binary: &Path| {
            let host = gather_host(&anchors, &|_| None, Some(binary));
            let inputs = launch_inputs(
                &host,
                &SandboxFsFacts {
                    working_dir: sandbox.clone(),
                    ..SandboxFsFacts::default()
                },
                &|_| None,
                &[],
            );
            (
                host.provider_binary_dirs,
                rsi_common::worker_fs_isolation::SessionFsPolicy::for_launch(&inputs, &anchors),
            )
        };
        let ro = rsi_common::worker_fs_isolation::FsAccess::Ro;
        let binary = codex.join("bin/codex.js");

        std::os::unix::fs::symlink(&scope, &sibling).unwrap();
        let (dirs, policy) = policy_for(&binary);
        assert!(dirs.contains(&codex), "{dirs:?}");
        assert!(!dirs.contains(&scope), "{dirs:?}");
        assert!(policy.allows(&codex.join("package.json"), ro));
        assert!(!policy.allows(&other, ro));

        std::fs::remove_file(&sibling).unwrap();
        let nested = root.join(format!("elsewhere/codex-{suffix}"));
        std::fs::create_dir_all(nested.join("node_modules/other")).unwrap();
        std::fs::write(nested.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&nested, &sibling).unwrap();
        let (dirs, policy) = policy_for(&binary);
        assert!(!dirs.contains(&nested), "{dirs:?}");
        assert!(!policy.allows(&nested.join("node_modules/other"), ro));

        std::fs::remove_file(&sibling).unwrap();
        let store = root.join(format!("store/codex-{suffix}"));
        std::fs::create_dir_all(store.join("bin")).unwrap();
        std::fs::write(store.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&store, &sibling).unwrap();
        let (dirs, policy) = policy_for(&binary);
        assert!(dirs.contains(&store), "{dirs:?}");
        assert!(policy.allows(&store.join("bin"), ro));
        assert!(!policy.allows(&other, ro));
    }

    // #9618: verify absent legacy `config` yields zero missing cargo grants, missing `.package-cache` is created and granted Rw, and credentials remain ungranted.
    #[test]
    fn cargo_home_probes_existing_children_creates_missing_package_cache_and_skips_credentials() {
        use rsi_common::worker_fs_isolation::{FsAccess, SessionFsPolicy};

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();

        // #9618: (a) & (d) realistic `~/.cargo` with `config.toml` and no legacy `config`.
        let home = root.join("realistic-home");
        let cargo = home.join(".cargo");
        let sandbox = home.join(".rsi-seed/sandboxes/one");
        std::fs::create_dir_all(cargo.join("registry")).unwrap();
        std::fs::create_dir_all(cargo.join("bin")).unwrap();
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(cargo.join("config.toml"), "[net]\noffline = true\n").unwrap();
        std::fs::write(cargo.join(".package-cache"), b"").unwrap();
        std::fs::write(cargo.join("credentials.toml"), "token = \"decoy\"\n").unwrap();
        std::fs::write(cargo.join("credentials"), "token = \"decoy\"\n").unwrap();

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let host = gather_host(&anchors, &|_| None, None);
        assert_eq!(
            host.cargo_ro,
            vec![
                cargo.join("registry"),
                cargo.join("bin"),
                cargo.join("config.toml"),
            ]
        );
        assert_eq!(host.cargo_rw_files, vec![cargo.join(".package-cache")]);

        let inputs = launch_inputs(
            &host,
            &SandboxFsFacts {
                working_dir: sandbox.clone(),
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(policy.allows(&cargo.join(".package-cache"), FsAccess::Rw));
        assert!(policy.allows(&cargo.join("registry/index"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join("registry/index"), FsAccess::Rw));
        assert!(policy.allows(&cargo.join("config.toml"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join("config"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join("credentials.toml"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join("credentials"), FsAccess::Ro));
        for grant in policy
            .grants
            .iter()
            .filter(|grant| grant.source == "cargo_home")
        {
            assert!(
                grant.path.exists(),
                "cargo_home grant must exist on disk: {}",
                grant.path.display()
            );
        }
        #[cfg(target_os = "linux")]
        if crate::landlock::available() {
            let fence = crate::landlock::LandlockFence::from_policy(&policy).unwrap();
            let missing_cargo: Vec<_> = fence
                .missing()
                .iter()
                .filter(|path| path.starts_with(&cargo))
                .collect();
            assert!(
                missing_cargo.is_empty(),
                "expected zero missing cargo_home grants, got {missing_cargo:?}"
            );
        }

        // #9618: (b) fresh `~/.cargo` without `.package-cache` creates it as a regular file and grants Rw.
        let fresh_home = root.join("fresh-home");
        let fresh_cargo = fresh_home.join(".cargo");
        let fresh_sandbox = fresh_home.join(".rsi-seed/sandboxes/two");
        std::fs::create_dir_all(fresh_cargo.join("registry")).unwrap();
        std::fs::create_dir_all(&fresh_sandbox).unwrap();
        assert!(!fresh_cargo.join(".package-cache").exists());

        let fresh_anchors = HostAnchors {
            home: fresh_home.clone(),
            data_dir: fresh_home.join(".rsi-seed"),
            sandbox_base: fresh_home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let fresh_host = gather_host(&fresh_anchors, &|_| None, None);
        let pkg_cache = fresh_cargo.join(".package-cache");
        let meta = std::fs::symlink_metadata(&pkg_cache).expect("created .package-cache");
        assert!(meta.file_type().is_file(), "expected regular file");
        assert_eq!(fresh_host.cargo_rw_files, vec![pkg_cache.clone()]);
        assert_eq!(fresh_host.cargo_ro, vec![fresh_cargo.join("registry")]);

        let fresh_inputs = launch_inputs(
            &fresh_host,
            &SandboxFsFacts {
                working_dir: fresh_sandbox,
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        let fresh_policy = SessionFsPolicy::for_launch(&fresh_inputs, &fresh_anchors);
        assert!(fresh_policy.allows(&pkg_cache, FsAccess::Rw));
    }

    // #9618: (c) symlinks inside `~/.cargo` that escape `cargo` are excluded by starts_with(&cargo) and not granted.
    #[cfg(unix)]
    #[test]
    fn cargo_home_symlinks_escaping_cargo_home_are_excluded() {
        use rsi_common::worker_fs_isolation::{FsAccess, SessionFsPolicy};

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let cargo = home.join(".cargo");
        let sandbox = home.join(".rsi-seed/sandboxes/one");
        let outside = root.join("outside");
        std::fs::create_dir_all(&cargo).unwrap();
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_config = outside.join("secret-config");
        let outside_cache = outside.join("secret-cache");
        std::fs::write(&outside_config, "secret\n").unwrap();
        std::fs::write(&outside_cache, "secret\n").unwrap();
        std::fs::write(cargo.join("config.toml"), "[net]\noffline = true\n").unwrap();
        std::fs::write(cargo.join("credentials.toml"), "token = \"decoy\"\n").unwrap();
        std::os::unix::fs::symlink(&outside_config, cargo.join("config")).unwrap();
        std::os::unix::fs::symlink(&outside_cache, cargo.join(".package-cache")).unwrap();

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let host = gather_host(&anchors, &|_| None, None);
        assert_eq!(host.cargo_ro, vec![cargo.join("config.toml")]);
        assert!(host.cargo_rw_files.is_empty(), "{:?}", host.cargo_rw_files);

        let inputs = launch_inputs(
            &host,
            &SandboxFsFacts {
                working_dir: sandbox,
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(policy.allows(&cargo.join("config.toml"), FsAccess::Ro));
        assert!(!policy.allows(&outside_config, FsAccess::Ro));
        assert!(!policy.allows(&outside_cache, FsAccess::Ro));
        assert!(!policy.allows(&cargo.join("credentials.toml"), FsAccess::Ro));
    }

    // #9618: in-tree symlinks inside `$CARGO_HOME` (`.package-cache -> bin`, `.package-cache -> credentials.toml`, `config -> credentials.toml`) must never be followed or escalate access.
    #[cfg(unix)]
    #[test]
    fn cargo_home_in_tree_symlinks_are_excluded() {
        use rsi_common::worker_fs_isolation::{FsAccess, SessionFsPolicy};

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();

        // #9618: case 1: `~/.cargo/.package-cache -> bin` and `config -> credentials.toml`.
        let home = root.join("home");
        let cargo = home.join(".cargo");
        let sandbox = home.join(".rsi-seed/sandboxes/one");
        std::fs::create_dir_all(cargo.join("bin")).unwrap();
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(cargo.join("config.toml"), "[net]\noffline = true\n").unwrap();
        std::fs::write(cargo.join("credentials.toml"), "token = \"decoy\"\n").unwrap();
        std::os::unix::fs::symlink(cargo.join("bin"), cargo.join(".package-cache")).unwrap();
        std::os::unix::fs::symlink(cargo.join("credentials.toml"), cargo.join("config")).unwrap();

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let host = gather_host(&anchors, &|_| None, None);
        assert!(host.cargo_rw_files.is_empty(), "{:?}", host.cargo_rw_files);
        assert_eq!(
            host.cargo_ro,
            vec![cargo.join("bin"), cargo.join("config.toml")]
        );

        let inputs = launch_inputs(
            &host,
            &SandboxFsFacts {
                working_dir: sandbox.clone(),
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(policy.allows(&cargo.join("bin"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join("bin"), FsAccess::Rw));
        assert!(policy.allows(&cargo.join("config.toml"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join("credentials.toml"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join(".package-cache"), FsAccess::Ro));

        // #9618: case 2: custom `$CARGO_HOME` with `.package-cache -> credentials.toml` and `config -> credentials.toml`.
        let custom_cargo = root.join("custom-cargo");
        std::fs::create_dir_all(&custom_cargo).unwrap();
        std::fs::write(custom_cargo.join("config.toml"), "[net]\noffline = true\n").unwrap();
        std::fs::write(custom_cargo.join("credentials.toml"), "token = \"decoy\"\n").unwrap();
        std::os::unix::fs::symlink(
            custom_cargo.join("credentials.toml"),
            custom_cargo.join(".package-cache"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            custom_cargo.join("credentials.toml"),
            custom_cargo.join("config"),
        )
        .unwrap();

        let custom_env_cargo = custom_cargo.clone();
        let custom_host = gather_host(
            &anchors,
            &move |name| (name == "CARGO_HOME").then(|| custom_env_cargo.clone().into_os_string()),
            None,
        );
        assert!(
            custom_host.cargo_rw_files.is_empty(),
            "{:?}",
            custom_host.cargo_rw_files
        );
        assert_eq!(custom_host.cargo_ro, vec![custom_cargo.join("config.toml")]);

        let custom_inputs = launch_inputs(
            &custom_host,
            &SandboxFsFacts {
                working_dir: sandbox,
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        let custom_policy = SessionFsPolicy::for_launch(&custom_inputs, &anchors);
        assert!(custom_policy.allows(&custom_cargo.join("config.toml"), FsAccess::Ro));
        assert!(!custom_policy.allows(&custom_cargo.join("credentials.toml"), FsAccess::Ro));
        assert!(!custom_policy.allows(&custom_cargo.join("credentials.toml"), FsAccess::Rw));
    }

    // #9618: a directory at `.package-cache` is rejected because only a regular lockfile may enter `cargo_rw_files`.
    #[test]
    fn cargo_home_directory_package_cache_is_excluded() {
        use rsi_common::worker_fs_isolation::{FsAccess, SessionFsPolicy};

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let cargo = home.join(".cargo");
        let sandbox = home.join(".rsi-seed/sandboxes/one");
        std::fs::create_dir_all(cargo.join(".package-cache")).unwrap();
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(cargo.join("config.toml"), "[net]\noffline = true\n").unwrap();

        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let host = gather_host(&anchors, &|_| None, None);
        assert!(host.cargo_rw_files.is_empty(), "{:?}", host.cargo_rw_files);
        assert_eq!(host.cargo_ro, vec![cargo.join("config.toml")]);

        let inputs = launch_inputs(
            &host,
            &SandboxFsFacts {
                working_dir: sandbox,
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(policy.allows(&cargo.join("config.toml"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join(".package-cache"), FsAccess::Ro));
        assert!(!policy.allows(&cargo.join(".package-cache"), FsAccess::Rw));
    }
}
