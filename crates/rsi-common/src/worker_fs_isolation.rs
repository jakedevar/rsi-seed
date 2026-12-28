//! Filesystem isolation for worker provider sessions (hub #6613 slice 1).
//!
//! #8920: The operator setting `worker_fs_isolation` (`off`, `probe`,
//! `enforce`) and its extra-path list, the never-grantable list, the
//! OS-neutral [`SessionFsPolicy`] a launch is confined by, and the status
//! report `GetWorkerIsolationStatus` returns. Everything here is portable and
//! pure apart from the write-time check of an operator extra path (it must
//! exist and be canonical); the Linux Landlock renderer and the canary live in
//! `rsi-worker-fence`.
//!
//! Design: `thoughts/shared/research/2026-11-10-6613-session-isolation-design.md`
//! (section 9 wins where it differs from the earlier sections).
//!
//! The claim is deliberately narrow ([`CLAIM`], decision D4): the fence closes
//! direct reads and writes by the provider process tree. On Landlock ABI 9 or
//! newer it also closes process creation through the same-UID systemd user
//! manager (hub #6636): path-based Unix `connect` is denied except to the
//! explicit [`SocketGrant`]s of the policy (the daemon socket
//! and the system resolver; the ssh agent is never granted, hub #7188 F3), so the user bus and `systemd/private` are out of
//! reach. Below ABI 9 the status carries `user_bus_reachable`
//! ([`kernel_residuals`]); every status carries [`ALWAYS_RESIDUALS`] (hub
//! #6678, the daemon socket, which stays connectable on purpose).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

/// The `UpdateDaemonConfig` field of the mode.
pub const FIELD: &str = "worker_fs_isolation";
/// The `UpdateDaemonConfig` field of the operator extra-path list.
pub const EXTRA_PATHS_FIELD: &str = "worker_fs_isolation_extra_paths";
/// Most operator extra paths accepted.
pub const MAX_EXTRA_PATHS: usize = 64;

/// Typed refusal: `enforce` cannot fence this launch (OS, kernel, provider,
/// policy construction).
pub const REASON_UNSUPPORTED: &str = "worker_fs_isolation_unsupported";
/// Typed refusal: the canary under the launch policy is red or has not run.
pub const REASON_PROBE_FAILED: &str = "worker_fs_isolation_probe_failed";
/// Typed refusal (hub #6921): the operator's Claude login has no usable access
/// token, or it expires too soon for a fenced launch. A fenced sandbox gets an
/// access-only copy (never the refresh token), so it cannot outlive the
/// operator's token; refresh the operator's login on the host and relaunch.
pub const REASON_LOGIN_EXPIRING: &str = "worker_fs_isolation_login_expiring";
/// Typed condition (hub #6928): under `enforce` the daemon ran the operator's
/// own `claude` CLI to refresh a login about to expire, and the login was not
/// renewed. The detail names the cause (`cli_unavailable`, `cli_timed_out`,
/// `offline`, `not_renewed`); run `claude` on the host to refresh it.
pub const REASON_LOGIN_REFRESH_FAILED: &str = "worker_fs_isolation_login_refresh_failed";

/// Residual: a confined tree can still ask the same-UID systemd user manager
/// to start an unconfined process (F1, #6636). Listed while nothing is
/// confined (`off`) and under a kernel below Landlock ABI 9
/// ([`UNIX_CONNECT_MIN_ABI`]), which cannot deny path-based Unix `connect`;
/// on ABI 9 or newer the fence denies it and the residual is gone.
pub const RESIDUAL_USER_BUS_REACHABLE: &str = "user_bus_reachable";
/// #6678: a residual on every status; the daemon socket stays connectable from a confined tree for the worker's own control calls.
/// #6678: Linux refuses operator-only methods to a peer in `seed-workers.slice` (`rsid_leaf::rpc_peer_scope`), not to a process started outside it.
/// #1552: macOS refuses them to a peer in the daemon's or a job's launchd coalition, not to a process launchd started; other systems have no peer check.
pub const RESIDUAL_DAEMON_SOCKET_REACHABLE: &str = "daemon_socket_reachable";
/// The residuals every status and every launch policy carries, in order.
pub const ALWAYS_RESIDUALS: [&str; 1] = [RESIDUAL_DAEMON_SOCKET_REACHABLE];
/// Residual: the launch would use a provider config dir outside its own
/// sandbox (the shared `~/.claude` and `~/.claude.json`, or an operator
/// `CLAUDE_CONFIG_DIR`). That dir holds `settings.json` hooks, `mcpServers`
/// commands, `CLAUDE.md` and commands which the operator's own, unfenced
/// Claude Code runs, so writing it is code execution outside the fence (hub
/// #6679, F7, D5). The policy never grants it: `enforce` gives each Claude
/// launch a per-sandbox `CLAUDE_CONFIG_DIR` and refuses a launch that still
/// names an outside one.
pub const RESIDUAL_CONFIG_DIR_SHARED: &str = "config_dir_shared";
/// Residual (hub #6679, #7188 N1): `SSH_AUTH_SOCK` is set and the kernel cannot
/// deny a path-based Unix `connect` (below Landlock ABI 9, or `off`). The agent
/// socket is never a [`SocketGrant`] (hub #7188 F3), but there nothing fences
/// it, so a worker can still ask the agent to sign with every key it holds.
/// The policy names it whenever the variable is set; the status drops it where
/// [`unix_connect_fenced`] holds ([`agent_residual_applies`]).
pub const RESIDUAL_SSH_AGENT_REACHABLE: &str = "ssh_agent_reachable";

/// Whether [`RESIDUAL_SSH_AGENT_REACHABLE`] still holds under `mode` on a
/// kernel with `landlock_abi`: always while `off`, otherwise only where Unix
/// connect is not fenced.
#[must_use]
pub fn agent_residual_applies(mode: WorkerFsIsolationMode, landlock_abi: Option<i64>) -> bool {
    mode == WorkerFsIsolationMode::Off || !unix_connect_fenced(landlock_abi)
}
/// Residual (hub #6679): a shared build cache is granted rw (the sccache dir,
/// the build-slot root, the `repo-guard-cache`). Other workers read it, and so
/// do daemon-side build jobs: deploy builds are build jobs that use the same
/// `~/.rsi-seed/agent-sccache` (`deploy_build.rs` retries on an sccache transport
/// failure), so a poisoned compiler-cache entry can reach a deployed binary.
pub const RESIDUAL_SHARED_CACHE_WRITABLE: &str = "shared_cache_writable";
/// Residual (hub #6679): `/proc` is granted read-only whole. Landlock cannot
/// grant "this tree's processes only" (`/proc/self` is a magic link and
/// future pids cannot be named), so every same-UID process's `cmdline`,
/// `status` and `cwd` link are readable; `environ` and `mem` stay protected
/// by Landlock's ptrace rule (F8).
pub const RESIDUAL_PROC_READABLE: &str = "proc_readable";
/// Residual (hub #6679): the kernel's Landlock ABI is below 6, so signal and
/// abstract-Unix-socket scoping cannot be enforced: the tree can signal the
/// daemon and other workers and connect to abstract sockets outside it. On
/// ABI 6 or newer both scopes are always enforced.
pub const RESIDUAL_SIGNALS_UNSCOPED: &str = "signals_unscoped";
/// The Landlock ABI that adds signal and abstract-socket scoping.
pub const SCOPE_MIN_ABI: i64 = 6;
/// Residual (hub #7225, S3 of #6635): the launch's sandbox is a *linked* git
/// worktree, so its refs, `packed-refs` and objects live in the hub's common
/// dir and the fence must grant that dir's `refs`, `logs` and `objects` rw. A
/// private sandbox (its own clone, reading hub objects through alternates)
/// gets no hub write grant at all and never reports this residual. Same string
/// as `rsid_core::sandbox_git::RESIDUAL_SHARED_GIT_STORE`.
pub const RESIDUAL_SHARED_GIT_STORE: &str = "shared_git_store";

/// The Landlock ABI that adds `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` (hub #6636):
/// the right to look up (`connect(2)`, `sendmsg(2)` with a recipient) a
/// path-based Unix socket created outside the domain.
pub const UNIX_CONNECT_MIN_ABI: i64 = 9;

/// True when a kernel with `landlock_abi` can deny path-based Unix `connect`
/// outside the policy's [`SocketGrant`]s.
#[must_use]
pub fn unix_connect_fenced(landlock_abi: Option<i64>) -> bool {
    landlock_abi.is_some_and(|abi| abi >= UNIX_CONNECT_MIN_ABI)
}

/// The residuals the kernel's Landlock ABI adds to a status: the user bus
/// below ABI 9 (or without Landlock), unscoped signals below ABI 6.
#[must_use]
pub fn kernel_residuals(landlock_abi: Option<i64>) -> Vec<&'static str> {
    let mut residuals = Vec::new();
    if !unix_connect_fenced(landlock_abi) {
        residuals.push(RESIDUAL_USER_BUS_REACHABLE);
    }
    if landlock_abi.is_some_and(|abi| abi < SCOPE_MIN_ABI) {
        residuals.push(RESIDUAL_SIGNALS_UNSCOPED);
    }
    residuals
}

/// The one-sentence claim of decision D4, shown by the status read, the
/// settings row and the RPC contract.
pub const CLAIM: &str = "worker_fs_isolation closes direct reads and writes by a worker's provider process tree (the model's tools and anything it runs in-tree). On Landlock ABI 9 or newer it also denies path-based Unix connect outside an explicit list (the daemon socket, the system resolver), so the same-UID systemd user manager (systemd-run --user, any user-bus client) is out of reach and the tree cannot ask it to start an unconfined process (hub #6636); below ABI 9 the status lists user_bus_reachable and that escape stays open. Enforce is not a security boundary while any residual is listed. The daemon socket stays connectable on purpose: on Linux the daemon refuses operator-only methods to a peer inside seed-workers.slice, not to a process started outside it; on macOS to a peer in the daemon's own launchd coalition or a job's, not to a process launchd started on a worker's request; other systems have no peer check (daemon_socket_reachable, hub #6678, #1552). Each enforced Claude launch gets its own per-sandbox CLAUDE_CONFIG_DIR, and each enforced Codex or CodexAppServer launch its own per-sandbox CODEX_HOME, each holding an access-only copy of the operator's login; the shared ~/.claude, ~/.claude.json and ~/.codex are never granted, because the operator's unfenced CLIs run their hooks and MCP commands and they hold the refresh tokens. Each enforced Antigravity launch runs with its own per-sandbox HOME holding an access-only copy of the operator's Antigravity login; the shared ~/.gemini is never granted. Shared build caches stay writable (shared_cache_writable: deploy builds read the same sccache, #6911); /proc stays readable (proc_readable).";

/// The operator mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerFsIsolationMode {
    /// Nothing changes: launches are byte-identical to the pre-feature build.
    #[default]
    Off,
    /// Build the policy and run the canary, never confine, never refuse.
    Probe,
    /// #7697: confine Claude, Codex, CodexAppServer and Antigravity launches; refuse every launch that cannot be fenced.
    Enforce,
}

impl WorkerFsIsolationMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Probe, Self::Enforce];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Probe => "probe",
            Self::Enforce => "enforce",
        }
    }

    /// Case- and whitespace-insensitive parse; `None` for anything else.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "probe" => Some(Self::Probe),
            "enforce" => Some(Self::Enforce),
            _ => None,
        }
    }

    /// The write-time validation of `UpdateDaemonConfig`.
    ///
    /// # Errors
    /// The value is not one of `off`, `probe`, `enforce`.
    pub fn from_value(value: &Value) -> Result<Self, String> {
        value
            .as_str()
            .and_then(Self::parse)
            .ok_or_else(|| format!("{FIELD} must be one of off, probe, enforce"))
    }
}

/// Access granted beneath one path. Execute is granted with every read: any
/// readable file can be copied into the writable sandbox and run there, so a
/// separate execute list would confine nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsAccess {
    /// Read, list and execute.
    Ro,
    /// Read, list, execute and every write (create, remove, truncate, rename).
    Rw,
}

impl FsAccess {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ro => "ro",
            Self::Rw => "rw",
        }
    }
}

/// One operator extra path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraPath {
    pub path: String,
    pub access: FsAccess,
}

/// The host locations the never-grantable list is anchored at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAnchors {
    pub home: PathBuf,
    /// The daemon data directory (`~/.rsi-seed`).
    pub data_dir: PathBuf,
    /// The sandbox base (`~/.rsi-seed/sandboxes` by default).
    pub sandbox_base: PathBuf,
    pub xdg_runtime_dir: Option<PathBuf>,
    /// The shared build volume (`/srv/rsi-build`), never granted whole.
    pub build_volume: Option<PathBuf>,
    /// `SEED_TARGET_POOL_ROOT`, never granted whole.
    pub target_pool_root: Option<PathBuf>,
    /// The daemon's own `CLAUDE_CONFIG_DIR` (absolute), never granted (hub
    /// #6921): it is the operator's login and config when set, like `~/.claude`.
    pub claude_config_dir: Option<PathBuf>,
    /// #7697: the daemon's own `CODEX_HOME`, never granted, like `~/.codex`.
    pub codex_home: Option<PathBuf>,
    /// #7744: the daemon socket's parent, whose `turns/` holds the spools and launch records.
    pub daemon_state_dir: Option<PathBuf>,
}

impl HostAnchors {
    /// Every anchor that exists, canonicalized (hub #6679): the grants are
    /// canonical, so a symlinked home or data dir would otherwise make the
    /// never-grant rules, the `dir != home` PATH filter and the extra-path
    /// check compare two spellings of one directory and stop matching. An
    /// anchor that does not exist yet is canonical up to its deepest existing
    /// ancestor ([`canonical_prefix`]).
    #[must_use]
    pub fn canonicalized(self) -> Self {
        let canonical = |path: PathBuf| canonical_prefix(&path);
        Self {
            home: canonical(self.home),
            data_dir: canonical(self.data_dir),
            sandbox_base: canonical(self.sandbox_base),
            xdg_runtime_dir: self.xdg_runtime_dir.map(canonical),
            build_volume: self.build_volume.map(canonical),
            target_pool_root: self.target_pool_root.map(canonical),
            claude_config_dir: self.claude_config_dir.map(canonical),
            codex_home: self.codex_home.map(canonical),
            daemon_state_dir: self.daemon_state_dir.map(canonical),
        }
    }

    /// Anchors from this process's environment (`HOME`, `XDG_RUNTIME_DIR`,
    /// `SEED_TARGET_POOL_ROOT`, `SEED_BUILD_VOLUME_DIR`), canonicalized
    /// ([`Self::canonicalized`]). `None` without a home.
    #[must_use]
    pub fn for_this_host(sandbox_base: PathBuf) -> Option<Self> {
        let home = dirs::home_dir()?;
        let absolute = |name: &str| {
            crate::identity::env_var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let target_pool_root = absolute("SEED_TARGET_POOL_ROOT");
        let build_volume = absolute("SEED_BUILD_VOLUME_DIR").or_else(|| {
            target_pool_root
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        });
        Some(
            Self {
                data_dir: crate::identity::home(),
                home,
                sandbox_base,
                xdg_runtime_dir: absolute("XDG_RUNTIME_DIR"),
                build_volume,
                target_pool_root,
                claude_config_dir: absolute("CLAUDE_CONFIG_DIR"),
                codex_home: absolute("CODEX_HOME"),
                daemon_state_dir: crate::identity::default_socket_path()
                    .parent()
                    .filter(|dir| dir.is_absolute())
                    .map(Path::to_path_buf),
            }
            .canonicalized(),
        )
    }
}

/// `path` with its deepest existing ancestor canonicalized and the missing
/// rest appended unchanged; `path` itself when no ancestor resolves (a
/// relative path).
#[must_use]
pub fn canonical_prefix(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(resolved) = std::fs::canonicalize(cursor) {
            let mut out = resolved;
            for name in rest.iter().rev() {
                out.push(name);
            }
            return out;
        }
        match (cursor.parent(), cursor.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cursor = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// One never-grantable rule. A grant conflicts with a rule when it would
/// expose any path the rule protects: Landlock has no carve-out beneath a
/// granted parent, so an ancestor of a protected path conflicts too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeverGrantRule {
    /// The path, everything beneath it except the listed exceptions, and every
    /// ancestor.
    Subtree { path: PathBuf, except: Vec<PathBuf> },
    /// The path itself and every ancestor; descendants may be granted (the
    /// sandbox base, the build volume, the data dir).
    Exact(PathBuf),
    /// Entries of `dir` whose name starts with `prefix` (and `dir` and its
    /// ancestors).
    NamePrefix { dir: PathBuf, prefix: &'static str },
    /// Entries of `dir` whose name contains `needle` (`*.db*`).
    NameContains { dir: PathBuf, needle: &'static str },
}

impl NeverGrantRule {
    /// The protected anchor, for messages.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Subtree { path, .. } | Self::Exact(path) => path.display().to_string(),
            Self::NamePrefix { dir, prefix } => format!("{}/{prefix}*", dir.display()),
            Self::NameContains { dir, needle } => format!("{}/*{needle}*", dir.display()),
        }
    }

    fn anchor(&self) -> &Path {
        match self {
            Self::Subtree { path, .. } | Self::Exact(path) => path,
            Self::NamePrefix { dir, .. } | Self::NameContains { dir, .. } => dir,
        }
    }

    /// True when granting `candidate` would expose what this rule protects.
    #[must_use]
    pub fn conflicts(&self, candidate: &Path) -> bool {
        let anchor = self.anchor();
        if anchor.starts_with(candidate) {
            // `candidate` is the anchor or one of its ancestors.
            return true;
        }
        let Ok(rest) = candidate.strip_prefix(anchor) else {
            return false;
        };
        match self {
            Self::Subtree { except, .. } => !except.iter().any(|kept| candidate.starts_with(kept)),
            Self::Exact(_) => false,
            Self::NamePrefix { prefix, .. } => {
                first_name(rest).is_some_and(|n| n.starts_with(prefix))
            }
            Self::NameContains { needle, .. } => {
                first_name(rest).is_some_and(|n| n.contains(needle))
            }
        }
    }
}

fn first_name(rest: &Path) -> Option<&str> {
    rest.components()
        .next()
        .and_then(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
}

/// Home-relative credential stores (section 1.4 and D6). `.claude` and
/// `.claude.json` (hub #6921) hold the operator's Claude login and the hooks
/// and MCP commands the operator's unfenced CLI runs; no launch needs them
/// since each enforced Claude launch has its own config dir.
const HOME_SECRETS: &[&str] = &[
    ".claude",
    ".claude.json",
    ".aws",
    ".config/gcloud",
    ".azure",
    ".kube",
    ".docker",
    ".gnupg",
    ".netrc",
    ".npmrc",
    "Library/Keychains",
    ".config/gh",
    ".local/share/keyrings",
    ".config/chromium",
    ".config/BraveSoftware",
    ".config/google-chrome",
    ".mozilla",
    ".password-store",
    ".pypirc",
    ".config/pip",
    ".git-credentials",
    ".pgpass",
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".codex",
    ".gemini",
    ".config/containers",
    ".m2",
];

// #9025: the mirror of built guard binaries and manifests inside the daemon's tool cache.
pub const GUARD_TOOL_PUBLISHED_DIR: &str = ".published";
// #9025: that mirror from the data dir: the one part of `jobs` a launch may read, never write.
pub const GUARD_TOOL_PUBLISHED: &str = "jobs/scoped-test-rust-tools/.published";

fn writes_published_tools(path: &Path, access: FsAccess, anchors: &HostAnchors) -> bool {
    access == FsAccess::Rw && path.starts_with(anchors.data_dir.join(GUARD_TOOL_PUBLISHED))
}

/// Data-dir entries never granted (D6 plus section 1.4).
const DATA_DIR_SECRETS: &[&str] = &[
    "object-stores",
    "git-push-consents",
    "cloud",
    "bedrock-token-venv",
    "jobs",
    "queue",
    "backups",
    "archive",
    "evidence",
    "scratch-registry",
    "vault",
];

/// The never-grantable list for this host. The `~/.ssh` rule keeps `config`
/// and `known_hosts` grantable; no key file is granted (hub #6637: a worker
/// publishes through `AgentPublishSource`, so the daemon holds the push key).
#[must_use]
pub fn never_grant(anchors: &HostAnchors) -> Vec<NeverGrantRule> {
    never_grant_beside(anchors, crate::identity::old_harness_property())
}

/// [`never_grant`] beside a stated list of the old harness's property (#9517).
#[must_use]
pub fn never_grant_beside(
    anchors: &HostAnchors,
    old_harness: &crate::identity::old_harness::Property,
) -> Vec<NeverGrantRule> {
    let home = &anchors.home;
    let data = &anchors.data_dir;
    let mut rules = vec![
        NeverGrantRule::Exact(home.clone()),
        NeverGrantRule::Exact(data.clone()),
        NeverGrantRule::Exact(anchors.sandbox_base.clone()),
        NeverGrantRule::Subtree {
            path: home.join(".ssh"),
            except: vec![home.join(".ssh/config"), home.join(".ssh/known_hosts")],
        },
    ];
    rules.extend(
        turns_dirs(anchors)
            .into_iter()
            .map(|path| NeverGrantRule::Subtree {
                path,
                except: Vec::new(),
            }),
    );
    rules.extend(HOME_SECRETS.iter().map(|name| NeverGrantRule::Subtree {
        path: home.join(name),
        except: Vec::new(),
    }));
    // hub #6921: the daemon's own `CLAUDE_CONFIG_DIR` is the operator's login
    // and config wherever it lives.
    if let Some(dir) = &anchors.claude_config_dir {
        rules.push(NeverGrantRule::Subtree {
            path: dir.clone(),
            except: Vec::new(),
        });
    }
    if let Some(dir) = &anchors.codex_home {
        rules.push(NeverGrantRule::Subtree {
            path: dir.clone(),
            except: Vec::new(),
        });
    }
    // #9517: the old harness's property, whole: its home (database, socket,
    // vault, backups, turns, install, every sandbox), its repository checkout,
    // its shared cargo target and its build volume. No grant of any source
    // (working directory, cargo target, `PATH`, an extra path) reaches into
    // one, and none covers one from above. The list is `identity::old_harness`:
    // (a test build's host list leaves out the roots the test process lives in)
    // the roots under this launch's home, and the host's (which also knows the
    // passwd home and where a symlinked root leads).
    let old = crate::identity::old_harness::Property::under_user_homes(std::slice::from_ref(home));
    for path in old.roots().iter().chain(old_harness.roots()) {
        let rule = NeverGrantRule::Subtree {
            path: path.clone(),
            except: Vec::new(),
        };
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    rules.push(NeverGrantRule::NamePrefix {
        dir: home.clone(),
        prefix: ".yarnrc",
    });
    rules.extend(DATA_DIR_SECRETS.iter().map(|name| {
        NeverGrantRule::Subtree {
            path: data.join(name),
            except: Some(data.join(GUARD_TOOL_PUBLISHED))
                .filter(|published| published.starts_with(data.join(name)))
                .into_iter()
                .collect(),
        }
    }));
    for prefix in [
        "gm",
        "mgr",
        "memory",
        "daemon.",
        crate::identity::DB_FILENAME,
    ] {
        rules.push(NeverGrantRule::NamePrefix {
            dir: data.clone(),
            prefix,
        });
    }
    rules.push(NeverGrantRule::NameContains {
        dir: data.clone(),
        needle: ".db",
    });
    if let Some(runtime) = &anchors.xdg_runtime_dir {
        rules.push(NeverGrantRule::Subtree {
            path: runtime.clone(),
            except: vec![runtime.join("cc-socks")],
        });
    }
    if let Some(volume) = &anchors.build_volume {
        rules.push(NeverGrantRule::Exact(volume.clone()));
    }
    if let Some(pool) = &anchors.target_pool_root {
        rules.push(NeverGrantRule::Exact(pool.clone()));
    }
    rules
}

fn turns_dirs(anchors: &HostAnchors) -> Vec<PathBuf> {
    let mut dirs = vec![anchors.data_dir.join("turns")];
    if let Some(state) = &anchors.daemon_state_dir {
        dirs.push(state.join("turns"));
    }
    dirs.dedup();
    dirs
}

/// #9517: the root of the old harness's property that granting `candidate`
/// would reach, by what the property is and not only by the fixed rules of
/// [`never_grant_beside`]: the listed roots under this launch's home, the
/// host's list, and an old home under another name, which is recognised by
/// what it holds wherever it lies. Filesystem and socket grants both ask.
#[must_use]
pub fn old_harness_conflict(candidate: &Path, anchors: &HostAnchors) -> Option<String> {
    let listed = crate::identity::old_harness::Property::under_user_homes(std::slice::from_ref(
        &anchors.home,
    ));
    listed
        .roots()
        .iter()
        .find(|root| candidate.starts_with(root) || root.starts_with(candidate))
        .cloned()
        .or_else(|| crate::identity::old_harness_property().overlaps(candidate))
        .map(|root| root.display().to_string())
}

/// The first rule `candidate` conflicts with, described.
#[must_use]
pub fn never_grant_conflict(candidate: &Path, rules: &[NeverGrantRule]) -> Option<String> {
    rules
        .iter()
        .find(|rule| rule.conflicts(candidate))
        .map(NeverGrantRule::describe)
}

/// True when `path` is absolute and lexically normal: no `.`, `..`, repeated
/// or trailing separators.
#[must_use]
pub fn is_lexically_normal(path: &str) -> bool {
    let parsed = Path::new(path);
    if !parsed.is_absolute() {
        return false;
    }
    let mut rebuilt = PathBuf::new();
    for component in parsed.components() {
        match component {
            Component::RootDir | Component::Normal(_) | Component::Prefix(_) => {
                rebuilt.push(component.as_os_str());
            }
            Component::CurDir | Component::ParentDir => return false,
        }
    }
    rebuilt.as_os_str() == parsed.as_os_str()
}

/// Validate and normalize the operator extra-path list at write time.
///
/// Accepts a JSON array of `{path, access}` objects, a string holding one, or
/// `null` / `""` / `clear` / `none` (empty list). Every path must be absolute,
/// canonical (it exists and resolves to itself, so no symlink), a directory or
/// file, and must not be `/`, `$HOME`, an ancestor of the data dir or on the
/// never-grantable list. Duplicates keep the widest access.
///
/// # Errors
/// A message naming the offending entry.
pub fn normalize_extra_paths(
    value: &Value,
    anchors: &HostAnchors,
) -> Result<Vec<ExtraPath>, String> {
    let entries: Vec<ExtraPath> = match value {
        Value::Null => return Ok(Vec::new()),
        Value::String(text) => {
            let trimmed = text.trim();
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "" | "clear" | "none" | "[]"
            ) {
                return Ok(Vec::new());
            }
            let parsed: Value = serde_json::from_str(trimmed).map_err(|error| {
                format!(
                    "{EXTRA_PATHS_FIELD}: expected a JSON array such as [{{\"path\":\"/opt/tool\",\"access\":\"ro\"}}]: {error}"
                )
            })?;
            if parsed.is_string() {
                return Err(format!("{EXTRA_PATHS_FIELD}: expected a JSON array"));
            }
            return normalize_extra_paths(&parsed, anchors);
        }
        Value::Array(_) => serde_json::from_value(value.clone()).map_err(|error| {
            format!("{EXTRA_PATHS_FIELD}: each entry is {{\"path\":<absolute path>,\"access\":\"ro\"|\"rw\"}}: {error}")
        })?,
        _ => return Err(format!("{EXTRA_PATHS_FIELD}: expected a JSON array")),
    };
    if entries.len() > MAX_EXTRA_PATHS {
        return Err(format!(
            "{EXTRA_PATHS_FIELD}: at most {MAX_EXTRA_PATHS} entries"
        ));
    }
    let rules = never_grant(anchors);
    let mut out: Vec<ExtraPath> = Vec::new();
    for entry in entries {
        if writes_published_tools(Path::new(&entry.path), entry.access, anchors) {
            return Err(format!(
                "{EXTRA_PATHS_FIELD}: {} refused: the published guard tools are read-only",
                entry.path
            ));
        }
        check_extra_path(&entry.path, anchors, &rules)?;
        match out.iter_mut().find(|kept| kept.path == entry.path) {
            Some(kept) => kept.access = kept.access.max(entry.access),
            None => out.push(entry),
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn check_extra_path(
    path: &str,
    anchors: &HostAnchors,
    rules: &[NeverGrantRule],
) -> Result<(), String> {
    let refuse = |why: &str| Err(format!("{EXTRA_PATHS_FIELD}: {path} refused: {why}"));
    if !is_lexically_normal(path) {
        return refuse("not an absolute, normalized path");
    }
    let parsed = Path::new(path);
    if parsed.parent().is_none() {
        return refuse("the filesystem root is never granted");
    }
    if parsed == anchors.home {
        return refuse("the home directory is never granted whole");
    }
    if anchors.data_dir.starts_with(parsed) {
        return refuse("an ancestor of the daemon data directory is never granted");
    }
    if parsed.starts_with(&anchors.sandbox_base) {
        // hub #6679: one list applies to every launch, so a path below the
        // sandbox base would reach into some other session's sandbox.
        return refuse("a path below the sandbox base would be granted to every other sandbox");
    }
    if let Some(rule) = never_grant_conflict(parsed, rules) {
        return refuse(&format!("it would expose the never-grantable {rule}"));
    }
    if let Some(root) = old_harness_conflict(parsed, anchors) {
        return refuse(&format!(
            "it would expose the old harness's property {root}"
        ));
    }
    let metadata = std::fs::metadata(parsed)
        .map_err(|error| format!("{EXTRA_PATHS_FIELD}: {path} refused: {error}"))?;
    if !(metadata.is_dir() || metadata.is_file()) {
        return refuse("not a directory or regular file");
    }
    match std::fs::canonicalize(parsed) {
        Ok(resolved) if resolved == parsed => Ok(()),
        Ok(resolved) => refuse(&format!(
            "not canonical (resolves to {})",
            resolved.display()
        )),
        Err(error) => refuse(&error.to_string()),
    }
}

/// One rule of a [`SessionFsPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsGrant {
    pub path: PathBuf,
    pub access: FsAccess,
    /// Where the grant comes from (`sandbox`, `system`, `extra`, ...).
    pub source: String,
}

/// A path-based Unix socket (or a directory of them) a confined tree may
/// `connect` to (hub #6636). On Landlock ABI 9 or newer every other pathname
/// socket created outside the tree's own domain is unreachable; below ABI 9
/// the list is informational. Sockets the tree creates itself are always
/// connectable (same domain), so a socket directory the tree owns needs none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocketGrant {
    pub path: PathBuf,
    /// Where the grant comes from (`daemon_socket`, `system`).
    pub source: String,
}

/// A grant the policy dropped, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedGrant {
    pub path: PathBuf,
    pub source: String,
    pub reason: String,
}

/// The ssh inputs of decision D2.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SshInputs {
    /// The daemon environment carries `SSH_AUTH_SOCK`: no key file and no
    /// socket is granted, but below Landlock ABI 9 the agent stays connectable
    /// ([`RESIDUAL_SSH_AGENT_REACHABLE`]).
    pub agent_socket: bool,
    pub config: Option<PathBuf>,
    pub known_hosts: Option<PathBuf>,
}

/// Everything a launch's policy is derived from. The gatherer
/// (`rsi-worker-fence` `host`) does the I/O; the policy only
/// filters and orders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchFsInputs {
    /// The sandbox root (cwd): read, write, execute.
    pub working_dir: PathBuf,
    /// The exact stamped `CARGO_TARGET_DIR` (F6, D7).
    pub cargo_target_dir: Option<PathBuf>,
    /// `TMPDIR` (normally `<sandbox>/.rsi-tmp`).
    pub tmpdir: Option<PathBuf>,
    /// The authenticated linked-worktree roots (`git_write_roots`).
    pub git_write_roots: Vec<PathBuf>,
    /// Read-only entries of the custody-recorded common dir (`config`,
    /// `HEAD`, `commondir`, `info`, `hooks`).
    pub git_common_ro: Vec<PathBuf>,
    /// Writable files at the common-dir top level (`packed-refs`).
    pub git_common_rw_files: Vec<PathBuf>,
    /// A private sandbox's one alternate object store (the hub's
    /// `<hub>/.git/objects`), authenticated by the gatherer. Granted read-only
    /// and nothing else of the hub (hub #7225).
    pub git_alternate_objects: Vec<PathBuf>,
    /// The sandbox is a linked worktree sharing the hub's git store: the
    /// policy reports [`RESIDUAL_SHARED_GIT_STORE`].
    pub shared_git_store: bool,
    /// The build-wrapper roots (`build_write_roots`: slot root, sccache).
    pub build_write_roots: Vec<PathBuf>,
    /// `~/.rsi-seed/install` (seed-rpc, seed-agent-mcp, seed-build-rustc).
    pub install_dir: Option<PathBuf>,
    pub guard_tools: Option<PathBuf>,
    // #9618: probed read-only entries under `$CARGO_HOME` (`registry`, `git`, `bin`, `config.toml`, `config`, `env`).
    pub cargo_ro: Vec<PathBuf>,
    // #9618: probed writable lockfile(s) under `$CARGO_HOME` (`.package-cache`).
    pub cargo_rw_files: Vec<PathBuf>,
    /// `$RUSTUP_HOME` (read only).
    pub rustup_home: Option<PathBuf>,
    /// The provider config dir the launch resolved (`CLAUDE_CONFIG_DIR`).
    /// Granted rw only when it lies inside the launch's own sandbox (the
    /// per-sandbox dir `enforce` assigns); anything else is refused (hub
    /// #6679).
    pub provider_config_dir: Option<PathBuf>,
    /// True when the launch names no `CLAUDE_CONFIG_DIR`, so the CLI would use
    /// the shared `~/.claude` and `~/.claude.json`: nothing is granted for
    /// them and the policy carries `config_dir_shared`.
    pub provider_config_dir_shared: bool,
    /// Directories holding the provider binary (read, execute).
    pub provider_binary_dirs: Vec<PathBuf>,
    /// Canonical `PATH` directories (read, execute).
    pub path_dirs: Vec<PathBuf>,
    /// `~/.gitconfig` (read only).
    pub gitconfig: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME/git` (`~/.config/git`: config, ignore, attributes;
    /// read only). Git refuses to run when a configured exclude file there is
    /// unreadable.
    pub git_xdg_config: Option<PathBuf>,
    pub ssh: SshInputs,
    /// `$XDG_RUNTIME_DIR/cc-socks` (rw: the CLI creates its socket there).
    pub messaging_socket_dir: Option<PathBuf>,
    pub daemon_rw_dirs: Vec<PathBuf>,
    /// Shared build caches other workers read too (the external target's
    /// `repo-guard-cache`): granted rw with `shared_cache_writable`.
    pub shared_cache_dirs: Vec<PathBuf>,
    /// Grants the gatherer already refused (hub #6679: a sandbox-derived
    /// path whose canonical form is not the daemon-supplied path, i.e. a
    /// symlink planted inside the sandbox). Carried into the policy's
    /// `refused`, so a required one refuses an enforced launch.
    pub refused: Vec<RefusedGrant>,
    /// The operator's extra paths (already validated at write time; checked
    /// again here because the host may have changed).
    pub extra: Vec<ExtraPath>,
    /// Pathname sockets the launch must keep connecting to (hub #6636): the
    /// daemon socket. The gatherer
    /// resolves them; they are exact sockets, never directories.
    pub unix_sockets: Vec<SocketGrant>,
}

/// System trees granted read-only (D7).
pub const SYSTEM_RO: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc",
    "/opt",
    "/sys",
    "/proc",
    "/run/systemd/resolve",
];
/// Device files granted read-write (D7), with device ioctls on Landlock ABI 5
/// or newer.
///
/// hub #6679 narrowed the devices: `/dev/pts` and `/dev/shm` are no longer
/// granted. Landlock binds a rule to a directory, not to the entries a tree
/// creates in it, so a `/dev/pts` rule opens every same-UID terminal (read the
/// operator's screen, write into it) and a `/dev/shm` rule opens every
/// same-UID shared-memory segment and semaphore (`shm_open` names are flat in
/// one directory). Only a private mount namespace (#6636) can give a tree its
/// own `/dev/pts` instance or `/dev/shm` tmpfs. Instead `/dev/ptmx` is
/// granted: a tree still allocates pseudo-terminals and reaches its own peer
/// through `TIOCGPTPEER` (glibc `openpty`), but cannot open another terminal
/// by path. `shm_open`/`sem_open` fail with `EACCES`; an operator who needs
/// them adds `/dev/shm` through `worker_fs_isolation_extra_paths`.
pub const SYSTEM_RW_FILES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
];

/// System directories whose sockets a tree may connect to (hub #6636): the
/// resolver's varlink socket (`nss-resolve` looks names up through it). The
/// directory is the `/run/systemd/resolve` grant above; nothing else under
/// `/run` is connectable.
pub const SYSTEM_UNIX_DIRS: &[&str] = &["/run/systemd/resolve"];

/// The OS-neutral grant list one launch is confined by.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFsPolicy {
    /// Sorted by path, deduplicated, covered descendants removed.
    pub grants: Vec<FsGrant>,
    /// The pathname sockets (or system socket directories) the tree may
    /// connect to; every other one is denied on Landlock ABI 9 or newer.
    #[serde(default)]
    pub unix_sockets: Vec<SocketGrant>,
    pub refused: Vec<RefusedGrant>,
    /// Residual names ([`ALWAYS_RESIDUALS`] always first, in order).
    pub residuals: Vec<String>,
}

impl SessionFsPolicy {
    /// Build the policy of one launch. Pure: no filesystem access.
    #[must_use]
    pub fn for_launch(inputs: &LaunchFsInputs, anchors: &HostAnchors) -> Self {
        Self::for_session_build(inputs, anchors, None, None)
    }

    /// A configured build disk is private even if PATH, operator extras, or a
    /// discovered shared cache would otherwise grant a peer. Compare the
    /// resolved grant with the original daemon-selected target.
    #[must_use]
    pub fn for_session_build(
        inputs: &LaunchFsInputs,
        anchors: &HostAnchors,
        root: Option<&Path>,
        target: Option<&Path>,
    ) -> Self {
        let mut rules = never_grant(anchors);
        let mut refused = inputs.refused.clone();
        if let Some(root) = root {
            let own = target.filter(|path| path.parent() == Some(root));
            if own.is_none() || own != inputs.cargo_target_dir.as_deref() {
                refused.push(RefusedGrant {
                    path: root.to_owned(),
                    source: "cargo_target".into(),
                    reason: "session build directory is missing or changed".into(),
                });
            }
            rules.push(NeverGrantRule::Subtree {
                path: root.to_owned(),
                except: own.into_iter().map(Path::to_owned).collect(),
            });
        }
        let mut turns = turns_dirs(anchors);
        // #9053: split database/socket deployments keep a separate turns/ tree; protect both without overwriting daemon_state_dir.
        for dir in &inputs.daemon_rw_dirs {
            if let Some(parent) = dir.parent()
                && parent.file_name() == Some(std::ffi::OsStr::new("turns"))
                && !turns.iter().any(|existing| existing == parent)
            {
                let parent = parent.to_path_buf();
                rules.push(NeverGrantRule::Subtree {
                    path: parent.clone(),
                    except: Vec::new(),
                });
                turns.push(parent);
            }
        }
        for rule in &mut rules {
            if let NeverGrantRule::Subtree { path, except } = rule
                && turns.contains(path)
            {
                except.extend(
                    inputs
                        .daemon_rw_dirs
                        .iter()
                        .filter(|dir| dir.parent() == Some(path.as_path()))
                        .cloned(),
                );
            }
        }
        let mut builder = Builder {
            rules: &rules,
            anchors,
            own_sandbox: &inputs.working_dir,
            grants: Vec::new(),
            refused,
        };
        for path in SYSTEM_RO {
            builder.add(Path::new(path), FsAccess::Ro, "system");
        }
        for path in SYSTEM_RW_FILES {
            builder.add(Path::new(path), FsAccess::Rw, "system");
        }
        builder.add(&inputs.working_dir, FsAccess::Rw, "sandbox");
        for (path, source) in [
            (&inputs.cargo_target_dir, "cargo_target"),
            (&inputs.tmpdir, "tmpdir"),
            (&inputs.messaging_socket_dir, "messaging_socket_dir"),
        ] {
            if let Some(path) = path {
                builder.add(path, FsAccess::Rw, source);
            }
        }
        // hub #6679: the provider config dir is code the CLI runs (hooks,
        // MCP commands, CLAUDE.md). Only a dir inside this launch's own
        // sandbox is granted; an outside one is the operator's or another
        // session's, which processes outside this fence execute.
        if let Some(dir) = &inputs.provider_config_dir {
            if dir.starts_with(&inputs.working_dir) && dir != &inputs.working_dir {
                builder.add(dir, FsAccess::Rw, SOURCE_PROVIDER_CONFIG_DIR);
            } else {
                builder.refused.push(RefusedGrant {
                    path: dir.clone(),
                    source: SOURCE_PROVIDER_CONFIG_DIR.into(),
                    reason: "a provider config dir outside this launch's own sandbox is shared config that processes outside the fence execute".into(),
                });
            }
        }
        for path in &inputs.git_write_roots {
            builder.add(path, FsAccess::Rw, "git_worktree");
        }
        for path in &inputs.git_common_ro {
            builder.add(path, FsAccess::Ro, "git_common");
        }
        for path in &inputs.git_common_rw_files {
            builder.add(path, FsAccess::Rw, "git_common");
        }
        for path in &inputs.git_alternate_objects {
            builder.add(path, FsAccess::Ro, "git_alternates");
        }
        for path in &inputs.build_write_roots {
            builder.add(path, FsAccess::Rw, "build_wrapper");
        }
        for path in &inputs.daemon_rw_dirs {
            builder.add(path, FsAccess::Rw, "daemon_owned");
        }
        // Discovery also looks one level above a directory named build-targets.
        if root.is_none() {
            for path in &inputs.shared_cache_dirs {
                builder.add(path, FsAccess::Rw, "guard_cache");
            }
        }
        for (path, source) in [
            (&inputs.install_dir, "rsi_install"),
            (&inputs.guard_tools, "guard_tools"),
            (&inputs.rustup_home, "rustup_home"),
            (&inputs.gitconfig, "gitconfig"),
            (&inputs.git_xdg_config, "gitconfig"),
        ] {
            if let Some(path) = path {
                builder.add(path, FsAccess::Ro, source);
            }
        }
        // #9618: emit only probed `$CARGO_HOME` children so absent entries (such as legacy `config`) leave zero missing grants.
        for path in &inputs.cargo_rw_files {
            builder.add(path, FsAccess::Rw, "cargo_home");
        }
        for path in &inputs.cargo_ro {
            builder.add(path, FsAccess::Ro, "cargo_home");
        }
        for path in &inputs.provider_binary_dirs {
            builder.add(path, FsAccess::Ro, "provider_binary");
        }
        for path in &inputs.path_dirs {
            builder.add(path, FsAccess::Ro, "path");
        }
        if let Some(config) = &inputs.ssh.config {
            builder.add(config, FsAccess::Ro, "ssh");
        }
        if let Some(known_hosts) = &inputs.ssh.known_hosts {
            builder.add(known_hosts, FsAccess::Ro, "ssh");
        }
        for extra in &inputs.extra {
            builder.add(Path::new(&extra.path), extra.access, "extra");
        }
        let grants = normalize_grants(builder.grants);
        let unix_sockets = socket_grants(inputs, anchors, &mut builder.refused);
        let mut residuals: Vec<String> = ALWAYS_RESIDUALS.map(str::to_string).to_vec();
        let config_refused = builder
            .refused
            .iter()
            .any(|refused| refused.source == SOURCE_PROVIDER_CONFIG_DIR);
        if inputs.provider_config_dir_shared || config_refused {
            residuals.push(RESIDUAL_CONFIG_DIR_SHARED.to_string());
        }
        if inputs.ssh.agent_socket {
            residuals.push(RESIDUAL_SSH_AGENT_REACHABLE.to_string());
        }
        if inputs.shared_git_store {
            residuals.push(RESIDUAL_SHARED_GIT_STORE.to_string());
        }
        let cache_rw = grants.iter().any(|grant| {
            grant.access == FsAccess::Rw
                && (grant.source == "build_wrapper" || grant.source == "guard_cache")
        });
        if cache_rw {
            residuals.push(RESIDUAL_SHARED_CACHE_WRITABLE.to_string());
        }
        if grants.iter().any(|grant| grant.path == Path::new("/proc")) {
            residuals.push(RESIDUAL_PROC_READABLE.to_string());
        }
        Self {
            grants,
            unix_sockets,
            refused: builder.refused,
            residuals,
        }
    }

    /// Lexical check: does some grant cover `path` with at least `access`?
    #[must_use]
    pub fn allows(&self, path: &Path, access: FsAccess) -> bool {
        self.grants
            .iter()
            .any(|grant| grant.access >= access && path.starts_with(&grant.path))
    }

    /// The first refused grant the launch cannot run without
    /// ([`REQUIRED_SOURCES`]); `enforce` refuses such a launch.
    #[must_use]
    pub fn required_refusal(&self) -> Option<&RefusedGrant> {
        self.refused
            .iter()
            .find(|refused| REQUIRED_SOURCES.contains(&refused.source.as_str()))
    }
}

/// The connectable sockets of a launch (hub #6636): the system socket
/// directories plus the launch's own sockets. A socket path that is, or
/// contains, the home, the data dir, the sandbox base or the runtime dir would
/// make the whole directory connectable (the user bus, `systemd/private`), so
/// it is refused, never granted. Sorted and deduplicated.
fn socket_grants(
    inputs: &LaunchFsInputs,
    anchors: &HostAnchors,
    refused: &mut Vec<RefusedGrant>,
) -> Vec<SocketGrant> {
    let mut sockets: Vec<SocketGrant> = SYSTEM_UNIX_DIRS
        .iter()
        .map(|path| SocketGrant {
            path: PathBuf::from(path),
            source: "system".into(),
        })
        .collect();
    let mut wide: Vec<&Path> = vec![anchors.home.as_path(), anchors.data_dir.as_path()];
    wide.push(anchors.sandbox_base.as_path());
    wide.extend(anchors.xdg_runtime_dir.as_deref());
    for socket in &inputs.unix_sockets {
        let reason = if !is_lexically_normal(&socket.path.to_string_lossy()) {
            Some("not an absolute, normalized path")
        } else if socket.path.parent().is_none()
            || wide.iter().any(|dir| dir.starts_with(&socket.path))
        {
            Some("names a directory that holds the user bus, the daemon data or other sandboxes")
        } else if old_harness_conflict(&socket.path, anchors).is_some() {
            // #9517: a socket of the old harness (its daemon's, or any below its
            // property) is refused as a file grant there is.
            Some("names a socket in the old harness's property")
        } else {
            None
        };
        match reason {
            Some(reason) => refused.push(RefusedGrant {
                path: socket.path.clone(),
                source: socket.source.clone(),
                reason: reason.into(),
            }),
            None => sockets.push(socket.clone()),
        }
    }
    sockets.sort_by(|a, b| a.path.cmp(&b.path));
    sockets.dedup_by(|a, b| a.path == b.path);
    sockets
}

/// The grant source of the provider config dir; a refusal from it refuses an
/// enforced launch.
pub const SOURCE_PROVIDER_CONFIG_DIR: &str = "provider_config_dir";

/// The grant source of the daemon socket (hub #6636): a launch whose tree
/// cannot reach the daemon cannot run its control calls, so a refusal of it
/// refuses the launch.
pub const SOURCE_DAEMON_SOCKET: &str = "daemon_socket";

/// Grant sources a launch cannot run without: when the policy refuses one of
/// them (a planted symlink, a dir outside the sandbox), `enforce` refuses the
/// launch instead of running it with a smaller grant set (hub #6679).
pub const REQUIRED_SOURCES: &[&str] = &[
    "sandbox",
    "cargo_target",
    "tmpdir",
    SOURCE_DAEMON_SOCKET,
    SOURCE_PROVIDER_CONFIG_DIR,
];

struct Builder<'a> {
    rules: &'a [NeverGrantRule],
    anchors: &'a HostAnchors,
    /// The launch's own sandbox: the only place below the sandbox base a
    /// grant may reach.
    own_sandbox: &'a Path,
    grants: Vec<FsGrant>,
    refused: Vec<RefusedGrant>,
}

impl Builder<'_> {
    fn add(&mut self, path: &Path, access: FsAccess, source: &str) {
        let refuse = |reason: String| RefusedGrant {
            path: path.to_path_buf(),
            source: source.to_string(),
            reason,
        };
        let text = path.to_string_lossy();
        if !is_lexically_normal(&text) {
            self.refused
                .push(refuse("not an absolute, normalized path".into()));
            return;
        }
        if path.parent().is_none() || path == self.anchors.home {
            self.refused.push(refuse(
                "the root and the home directory are never granted".into(),
            ));
            return;
        }
        if let Some(rule) = never_grant_conflict(path, self.rules) {
            self.refused
                .push(refuse(format!("would expose the never-grantable {rule}")));
            return;
        }
        if let Some(root) = old_harness_conflict(path, self.anchors) {
            self.refused.push(refuse(format!(
                "would expose the old harness's property {root}"
            )));
            return;
        }
        if writes_published_tools(path, access, self.anchors) {
            self.refused
                .push(refuse("the published guard tools are read-only".into()));
            return;
        }
        // hub #6679: other sandboxes were protected only by not being
        // granted. Any grant below the sandbox base must lie inside this
        // launch's own sandbox.
        if path.starts_with(&self.anchors.sandbox_base) && !path.starts_with(self.own_sandbox) {
            self.refused.push(refuse(format!(
                "below the sandbox base {} but outside this launch's own sandbox {}",
                self.anchors.sandbox_base.display(),
                self.own_sandbox.display()
            )));
            return;
        }
        self.grants.push(FsGrant {
            path: path.to_path_buf(),
            access,
            source: source.to_string(),
        });
    }
}

/// Sort, merge identical paths (widest access, first source) and drop a grant
/// an ancestor grant already covers with at least its access.
fn normalize_grants(mut grants: Vec<FsGrant>) -> Vec<FsGrant> {
    grants.sort_by(|a, b| a.path.cmp(&b.path));
    let mut merged: Vec<FsGrant> = Vec::new();
    for grant in grants {
        match merged.last_mut() {
            Some(last) if last.path == grant.path => last.access = last.access.max(grant.access),
            _ => merged.push(grant),
        }
    }
    let snapshot = merged.clone();
    merged.retain(|grant| {
        !snapshot.iter().any(|other| {
            other.path != grant.path
                && grant.path.starts_with(&other.path)
                && other.access >= grant.access
        })
    });
    merged
}

/// One canary case of a probe (decision D8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeCase {
    pub name: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// One probe run: the canary under the policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeReport {
    /// RFC3339 with nanoseconds.
    pub at: String,
    /// `startup`, `launch`, `operator`, `enforce_preflight`.
    pub trigger: String,
    pub ok: bool,
    pub wall_ms: u64,
    pub cases: Vec<ProbeCase>,
    /// Grants of the host policy that do not exist on this host.
    pub missing_grants: Vec<String>,
    /// Why the probe could not run at all (unsupported OS, kernel, setup).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A refused launch under `enforce`, or (in
/// [`WorkerIsolationStatus::login_conditions`]) an operator-login condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRefusal {
    pub at: String,
    pub provider: String,
    /// A `REASON_*` code of this module.
    pub code: String,
    pub detail: String,
}

/// The `GetWorkerIsolationStatus` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerIsolationStatus {
    /// The configured mode.
    pub mode: WorkerFsIsolationMode,
    /// `off`, `probing`, `enforcing`, `unsupported`, `probe_failed`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub os: String,
    /// The kernel Landlock ABI (Linux), `None` elsewhere or when unavailable.
    pub landlock_abi: Option<i64>,
    pub last_probe: Option<ProbeReport>,
    /// The host policy rendered (the canary sandbox stands in for the
    /// per-session sandbox, target and tmpdir).
    pub grants: Vec<FsGrant>,
    /// The pathname sockets the fenced tree may connect to (hub #6636); on
    /// Landlock ABI 9 or newer every other one is denied.
    #[serde(default)]
    pub unix_sockets: Vec<SocketGrant>,
    pub refused_grants: Vec<RefusedGrant>,
    pub missing_grants: Vec<String>,
    /// Distinct sessions confined since the daemon started.
    pub confined_sessions: u64,
    /// Provider launches confined since the daemon started.
    pub confined_launches: u64,
    pub refused_launches: u64,
    /// The last refused launch (never a login condition, hub #7013).
    pub last_refusal: Option<LaunchRefusal>,
    /// Hub #7013: the operator-login conditions held now, one per code
    /// ([`REASON_LOGIN_EXPIRING`] from the login-copy sweep,
    /// [`REASON_LOGIN_REFRESH_FAILED`] from the daemon's refresh run). No
    /// launch was refused for them and a green canary does not clear them;
    /// the sweep and the refresher clear their own once the login is usable,
    /// renewed or no longer due.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_conditions: Vec<LaunchRefusal>,
    /// Microseconds the last confined launch spent building its policy and
    /// ruleset: the launch latency the fence adds.
    #[serde(default)]
    pub last_fence_build_us: Option<u64>,
    pub residuals: Vec<String>,
    pub claim: String,
}

impl WorkerIsolationStatus {
    /// One line for the TUI settings row and health view.
    #[must_use]
    pub fn summary_line(&self) -> String {
        let probe = match &self.last_probe {
            Some(probe) if probe.ok => format!("probe green {}ms", probe.wall_ms),
            Some(probe) => format!(
                "probe RED ({})",
                probe
                    .error
                    .clone()
                    .or_else(|| probe
                        .cases
                        .iter()
                        .find(|case| !case.ok)
                        .map(|case| case.name.clone()))
                    .unwrap_or_default()
            ),
            None => "no probe yet".into(),
        };
        let abi = self.landlock_abi.map_or_else(
            || {
                if self.os == "macos" {
                    "Seatbelt".to_string()
                } else {
                    "no Landlock".to_string()
                }
            },
            |abi| format!("Landlock ABI {abi}"),
        );
        format!(
            "{} ({}): {probe}; {abi}; confined {} sessions, refused {} launches; residuals: {}",
            self.state,
            self.mode.as_str(),
            self.confined_sessions,
            self.refused_launches,
            self.residuals.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn anchors(home: &Path) -> HostAnchors {
        HostAnchors {
            home: home.to_path_buf(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: Some(PathBuf::from("/run/user/1000")),
            build_volume: Some(PathBuf::from("/srv/seed-build")),
            target_pool_root: Some(PathBuf::from("/srv/seed-build/target-pool")),
            claude_config_dir: Some(home.join(".config/claude-op")),
            codex_home: None,
            daemon_state_dir: None,
        }
    }

    fn home() -> PathBuf {
        PathBuf::from("/home/op")
    }

    fn launch() -> LaunchFsInputs {
        let home = home();
        let sandbox = home.join(".rsi-seed/sandboxes/aaaa");
        LaunchFsInputs {
            working_dir: sandbox.clone(),
            cargo_target_dir: Some(PathBuf::from("/srv/seed-build/build-targets/rsi-build-1")),
            tmpdir: Some(sandbox.join(".rsi-tmp")),
            git_write_roots: vec![
                home.join("code/proj/.git/worktrees/aaaa"),
                home.join("code/proj/.git/objects"),
                home.join("code/proj/.git/refs"),
                home.join("code/proj/.git/logs"),
            ],
            git_common_ro: vec![
                home.join("code/proj/.git/config"),
                home.join("code/proj/.git/hooks"),
            ],
            git_common_rw_files: vec![home.join("code/proj/.git/packed-refs")],
            git_alternate_objects: Vec::new(),
            shared_git_store: false,
            build_write_roots: vec![
                home.join(".rsi-seed/build-slots"),
                home.join(".rsi-seed/agent-sccache"),
            ],
            install_dir: Some(home.join(".rsi-seed/install")),
            guard_tools: Some(home.join(".rsi-seed").join(GUARD_TOOL_PUBLISHED)),
            // #9618: probed cargo_home grants matching a modern `~/.cargo` without legacy `config`.
            cargo_ro: vec![
                home.join(".cargo/registry"),
                home.join(".cargo/git"),
                home.join(".cargo/bin"),
                home.join(".cargo/config.toml"),
                home.join(".cargo/env"),
            ],
            cargo_rw_files: vec![home.join(".cargo/.package-cache")],
            rustup_home: Some(home.join(".rustup")),
            provider_config_dir: Some(sandbox.join(".rsi-tmp/claude-config")),
            provider_config_dir_shared: false,
            provider_binary_dirs: vec![home.join(".local/share/claude/versions")],
            path_dirs: vec![home.join(".local/bin"), PathBuf::from("/usr/bin")],
            gitconfig: Some(home.join(".gitconfig")),
            git_xdg_config: Some(home.join(".config/git")),
            ssh: SshInputs {
                agent_socket: false,
                config: Some(home.join(".ssh/config")),
                known_hosts: Some(home.join(".ssh/known_hosts")),
            },
            messaging_socket_dir: Some(PathBuf::from("/run/user/1000/cc-socks")),
            daemon_rw_dirs: vec![home.join(".rsi-seed/turns/inv-1")],
            shared_cache_dirs: vec![PathBuf::from("/srv/seed-build/repo-guard-cache")],
            refused: Vec::new(),
            extra: Vec::new(),
            unix_sockets: Vec::new(),
        }
    }

    #[test]
    fn mode_parses_and_defaults_off() {
        assert_eq!(WorkerFsIsolationMode::default(), WorkerFsIsolationMode::Off);
        assert_eq!(
            WorkerFsIsolationMode::parse(" Enforce "),
            Some(WorkerFsIsolationMode::Enforce)
        );
        assert_eq!(WorkerFsIsolationMode::parse("on"), None);
        assert!(WorkerFsIsolationMode::from_value(&json!(true)).is_err());
        for mode in WorkerFsIsolationMode::ALL {
            assert_eq!(WorkerFsIsolationMode::parse(mode.as_str()), Some(mode));
        }
    }

    // #9025
    #[test]
    fn the_published_guard_tools_are_the_one_readable_part_of_jobs() {
        let home = home();
        let policy = SessionFsPolicy::for_launch(&launch(), &anchors(&home));
        let published = home.join(".rsi-seed").join(GUARD_TOOL_PUBLISHED);
        assert!(published.ends_with(GUARD_TOOL_PUBLISHED_DIR));
        assert!(policy.allows(&published.join("s/bin/seed-repo-guard"), FsAccess::Ro));
        assert!(!policy.allows(&published.join("s/bin/seed-repo-guard"), FsAccess::Rw));
        let cache = published.parent().unwrap();
        for private in [
            "",
            "s/bin/seed-repo-guard",
            "s/holds/job",
            ".src/s/Cargo.toml",
            ".candidate-target/s/debug",
            "contained/s/bin",
        ] {
            assert!(
                !policy.allows(&cache.join(private), FsAccess::Ro),
                "{private}"
            );
        }
        for jobs in [".rsi-seed/jobs", ".rsi-seed/jobs/job/log"] {
            assert!(!policy.allows(&home.join(jobs), FsAccess::Ro), "{jobs}");
        }
    }

    // #9025: an operator extra path widens neither the mirror to writable nor the rest of `jobs`.
    #[test]
    fn extra_paths_never_write_the_guard_tools_or_read_their_build_inputs() {
        let home = home();
        let anchors = anchors(&home);
        let published = home.join(".rsi-seed").join(GUARD_TOOL_PUBLISHED);
        let source = published.parent().unwrap().join(".src");
        for (path, access) in [
            (published.clone(), FsAccess::Rw),
            (published.join("s/bin"), FsAccess::Rw),
            (source.clone(), FsAccess::Ro),
            (source, FsAccess::Rw),
        ] {
            let text = path.display().to_string();
            let error = normalize_extra_paths(
                &json!([{"path": text, "access": if access == FsAccess::Rw { "rw" } else { "ro" }}]),
                &anchors,
            )
            .unwrap_err();
            assert!(error.contains("refused"), "{error}");
            let mut inputs = launch();
            inputs.extra = vec![ExtraPath { path: text, access }];
            let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
            assert!(
                policy
                    .refused
                    .iter()
                    .any(|refused| refused.path == path && refused.source == "extra"),
                "{}",
                path.display()
            );
            assert!(!policy.allows(&path, FsAccess::Rw), "{}", path.display());
        }
    }

    #[test]
    fn external_build_output_excludes_peers_and_shared_cache() {
        let anchors = anchors(&home());
        let root = anchors.build_volume.as_ref().unwrap();
        let mut inputs = launch();
        let target = root.join("aaaa");
        inputs.cargo_target_dir = Some(target.clone());
        inputs.path_dirs.push(root.join("bbbb"));
        let beside = root.parent().unwrap().join("repo-guard-cache");
        inputs.shared_cache_dirs.push(beside.clone());
        inputs.extra.push(ExtraPath {
            path: root.parent().unwrap().display().to_string(),
            access: FsAccess::Rw,
        });
        assert!(
            inputs
                .shared_cache_dirs
                .contains(&root.join("repo-guard-cache"))
        );
        let policy =
            SessionFsPolicy::for_session_build(&inputs, &anchors, Some(root), Some(&target));
        assert!(policy.required_refusal().is_none());
        assert!(policy.allows(&target, FsAccess::Rw));
        inputs.cargo_target_dir = Some(root.join("bbbb"));
        let changed =
            SessionFsPolicy::for_session_build(&inputs, &anchors, Some(root), Some(&target));
        assert!(changed.required_refusal().is_some());
        for other in [
            root.clone(),
            root.join("bbbb"),
            beside,
            root.join("repo-guard-cache"),
        ] {
            assert!(!policy.allows(&other, FsAccess::Ro), "{}", other.display());
        }
    }

    #[test]
    fn policy_grants_the_launch_and_denies_the_never_grant_set() {
        let home = home();
        let anchors = anchors(&home);
        let policy = SessionFsPolicy::for_launch(&launch(), &anchors);
        let sandbox = home.join(".rsi-seed/sandboxes/aaaa");
        assert!(policy.allows(&sandbox.join("src/main.rs"), FsAccess::Rw));
        assert!(policy.allows(
            Path::new("/srv/seed-build/build-targets/rsi-build-1/debug/x"),
            FsAccess::Rw
        ));
        assert!(!policy.allows(&home.join(".ssh/github_ed25519"), FsAccess::Ro));
        // hub #7188 F4: the daemon's push trusts known_hosts, so a worker may read it
        // but never write it.
        assert!(policy.allows(&home.join(".ssh/known_hosts"), FsAccess::Ro));
        assert!(!policy.allows(&home.join(".ssh/known_hosts"), FsAccess::Rw));
        assert!(policy.allows(&home.join(".cargo/.package-cache"), FsAccess::Rw));
        assert!(policy.allows(&home.join(".config/git/ignore"), FsAccess::Ro));
        assert!(policy.allows(&home.join(".cargo/registry/index"), FsAccess::Ro));
        assert!(!policy.allows(&home.join(".cargo/registry/index"), FsAccess::Rw));
        assert!(policy.allows(Path::new("/run/user/1000/cc-socks/1.sock"), FsAccess::Rw));
        // hub #6679: the per-sandbox config dir is the only Claude config
        // granted; /dev/ptmx replaces the whole /dev/pts and /dev/shm.
        assert!(policy.allows(
            &sandbox.join(".rsi-tmp/claude-config/settings.json"),
            FsAccess::Rw
        ));
        assert!(policy.allows(Path::new("/dev/ptmx"), FsAccess::Rw));
        for denied in [
            home.join(".claude/settings.json"),
            home.join(".claude.json"),
            PathBuf::from("/dev/pts/0"),
            PathBuf::from("/dev/shm/sem.x"),
            home.join(".aws/credentials"),
            home.join(".ssh/id_rsa"),
            home.join(".config/gh/hosts.yml"),
            home.join(".rsi-seed/seed.db"),
            home.join(".rsi-seed/seed.db-wal"),
            home.join(".rsi-seed/daemon.log"),
            home.join(".rsi-seed/sandboxes/bbbb/secret"),
            home.join(".rsi-seed/build-targets/other"),
            home.join(".rsi-seed/turns/inv-2/output.json"),
            home.join("code/proj/.git/worktrees/bbbb/index"),
            PathBuf::from("/srv/seed-build/build-targets/rsi-build-2/x"),
            PathBuf::from("/srv/seed-build/target-pool/slot/x"),
            PathBuf::from("/run/user/1000/bus"),
            PathBuf::from("/run/user/1000/gnupg/S.gpg-agent"),
            home.join("other-project/file"),
        ] {
            assert!(
                !policy.allows(&denied, FsAccess::Ro),
                "{} must not be readable",
                denied.display()
            );
        }
        assert!(!policy.allows(&home.join("code/proj/.git/config"), FsAccess::Rw));
        assert_eq!(
            policy.residuals,
            vec![
                RESIDUAL_DAEMON_SOCKET_REACHABLE,
                RESIDUAL_SHARED_CACHE_WRITABLE,
                RESIDUAL_PROC_READABLE
            ]
        );
        assert!(policy.refused.is_empty(), "{:?}", policy.refused);
        assert_eq!(policy.required_refusal(), None);
    }

    /// Hub #7188 F3, N1: no ssh grant besides `config` and `known_hosts` (read
    /// only); the agent socket is never granted, and is named while SSH_AUTH_SOCK is set.
    #[test]
    fn the_ssh_agent_is_never_granted_and_known_hosts_is_read_only() {
        let home = home();
        let mut inputs = launch();
        inputs.build_write_roots.clear();
        inputs.shared_cache_dirs.clear();
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        assert!(!policy.allows(&home.join(".ssh/github_ed25519"), FsAccess::Ro));
        assert!(policy.allows(&home.join(".ssh/config"), FsAccess::Ro));
        assert!(!policy.allows(&home.join(".ssh/config"), FsAccess::Rw));
        assert!(policy.allows(&home.join(".ssh/known_hosts"), FsAccess::Ro));
        assert!(!policy.allows(&home.join(".ssh/known_hosts"), FsAccess::Rw));
        assert_eq!(
            policy.residuals,
            vec![RESIDUAL_DAEMON_SOCKET_REACHABLE, RESIDUAL_PROC_READABLE]
        );
        // Hub #7188 N1: with SSH_AUTH_SOCK set the agent is still never a
        // socket grant, but it is named until the kernel fences Unix connect.
        let sockets = policy.unix_sockets.clone();
        inputs.ssh.agent_socket = true;
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        assert_eq!(
            policy.unix_sockets, sockets,
            "setting SSH_AUTH_SOCK adds no socket"
        );
        assert_eq!(
            policy.residuals,
            vec![
                RESIDUAL_DAEMON_SOCKET_REACHABLE,
                RESIDUAL_SSH_AGENT_REACHABLE,
                RESIDUAL_PROC_READABLE
            ]
        );
        assert!(agent_residual_applies(
            WorkerFsIsolationMode::Enforce,
            Some(8)
        ));
        assert!(agent_residual_applies(WorkerFsIsolationMode::Off, Some(9)));
        assert!(!agent_residual_applies(
            WorkerFsIsolationMode::Enforce,
            Some(9)
        ));
    }

    /// Hub #6637: a worker publishes through `AgentPublishSource`, so no key
    /// file under `~/.ssh` is granted whatever the host's `ssh -G` resolves:
    /// the canary `cat ~/.ssh/<key>` is denied and only `config` and
    /// `known_hosts` remain.
    #[test]
    fn no_ssh_key_file_is_granted_and_only_config_and_known_hosts_are() {
        let home = home();
        for key in [
            "github_ed25519",
            "id_ed25519_rsi",
            "id_rsa",
            "authorized_keys",
        ] {
            let policy = SessionFsPolicy::for_launch(&launch(), &anchors(&home));
            assert!(
                !policy.allows(&home.join(".ssh").join(key), FsAccess::Ro),
                "{key} must not be readable"
            );
        }
        let grants: Vec<_> = SessionFsPolicy::for_launch(&launch(), &anchors(&home))
            .grants
            .into_iter()
            .filter(|grant| grant.path.starts_with(home.join(".ssh")))
            .map(|grant| grant.path)
            .collect();
        assert_eq!(
            grants,
            vec![home.join(".ssh/config"), home.join(".ssh/known_hosts")]
        );
        assert!(
            !SessionFsPolicy::for_launch(&launch(), &anchors(&home))
                .residuals
                .iter()
                .any(|residual| residual == "push_key_readable")
        );
    }

    #[test]
    fn root_home_data_dir_and_never_grant_paths_are_refused_as_grants() {
        let home = home();
        let mut inputs = launch();
        inputs.daemon_rw_dirs = vec![
            PathBuf::from("/"),
            home.clone(),
            home.join(".rsi-seed"),
            home.join(".rsi-seed/sandboxes"),
            home.join(".rsi-seed/cloud"),
            home.join(".rsi-seed/gm-seat"),
            home.join(".config"),
            PathBuf::from("/srv/seed-build"),
            PathBuf::from("/srv/seed-build/target-pool"),
            PathBuf::from("/run/user/1000"),
            PathBuf::from("relative/dir"),
            home.join(".rsi-seed/sandboxes/aaaa/../bbbb"),
        ];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        let refused: Vec<_> = policy
            .refused
            .iter()
            .filter(|r| r.source == "daemon_owned")
            .map(|r| r.path.clone())
            .collect();
        assert_eq!(refused, inputs.daemon_rw_dirs);
        assert!(!policy.allows(&home.join(".rsi-seed/cloud/x"), FsAccess::Ro));
    }

    #[test]
    fn grants_are_sorted_merged_and_covered_descendants_dropped() {
        let home = home();
        let mut inputs = launch();
        inputs.extra = vec![
            ExtraPath {
                path: home
                    .join(".rsi-seed/sandboxes/aaaa/sub")
                    .display()
                    .to_string(),
                access: FsAccess::Ro,
            },
            ExtraPath {
                path: "/opt/tool".into(),
                access: FsAccess::Rw,
            },
        ];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        let paths: Vec<_> = policy.grants.iter().map(|g| g.path.clone()).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(paths, sorted);
        // The sandbox already covers `sub` (rw >= ro); /opt (ro) does not
        // cover /opt/tool (rw), so both stay.
        assert!(!paths.contains(&home.join(".rsi-seed/sandboxes/aaaa/sub")));
        assert!(paths.contains(&PathBuf::from("/opt")));
        assert!(paths.contains(&PathBuf::from("/opt/tool")));
        // The tmpdir sits inside the sandbox and is merged away.
        assert!(!paths.contains(&home.join(".rsi-seed/sandboxes/aaaa/.rsi-tmp")));
    }

    #[test]
    fn never_grant_rules_cover_ancestors_descendants_and_exceptions() {
        let home = home();
        let rules = never_grant(&anchors(&home));
        for refused in [
            "/",
            "/home",
            "/home/op",
            "/home/op/.ssh",
            "/home/op/.ssh/id_ed25519",
            "/home/op/.config",
            "/home/op/.config/gh",
            "/home/op/.rsi-seed",
            "/home/op/.rsi-seed/seed.db",
            "/home/op/.rsi-seed/backup.db.1",
            "/home/op/.rsi-seed/mgr",
            "/home/op/.rsi-seed/gm-seat/x",
            "/home/op/.rsi-seed/sandboxes",
            "/home/op/.rsi-seed/git-push-consents/a",
            "/home/op/.rsi-seed/turns",
            "/home/op/.rsi-seed/turns/inv",
            "/home/op/.rsi-seed/turns/inv.launch.json",
            "/run/user/1000",
            "/run/user/1000/bus",
            "/srv/seed-build",
            "/srv",
            "/home/op/.claude",
            "/home/op/.claude/settings.json",
            "/home/op/.claude/.credentials.json",
            "/home/op/.claude.json",
            "/home/op/.config/claude-op",
            "/home/op/.config/claude-op/.credentials.json",
        ] {
            assert!(
                never_grant_conflict(Path::new(refused), &rules).is_some(),
                "{refused} must conflict"
            );
        }
        for allowed in [
            "/home/op/.ssh/config",
            "/home/op/.ssh/known_hosts",
            "/home/op/.rsi-seed/sandboxes/aaaa",
            "/home/op/.rsi-seed/install",
            "/run/user/1000/cc-socks",
            "/srv/seed-build/build-targets/rsi-build-1",
            "/usr",
            "/home/op/.cargo/registry",
            "/home/op/.claude-other",
            "/home/op/.local/share/claude/versions",
        ] {
            assert_eq!(
                never_grant_conflict(Path::new(allowed), &rules),
                None,
                "{allowed} must be grantable"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn extra_paths_validate_at_write_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let fake_home = root.join("home");
        std::fs::create_dir_all(fake_home.join(".aws")).unwrap();
        std::fs::create_dir_all(fake_home.join(".rsi-seed")).unwrap();
        std::fs::create_dir_all(root.join("tool/bin")).unwrap();
        std::fs::write(root.join("tool/file"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("tool"), root.join("link")).unwrap();
        let anchors = HostAnchors {
            home: fake_home.clone(),
            data_dir: fake_home.join(".rsi-seed"),
            sandbox_base: fake_home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let objects = anchors.data_dir.join("object-stores/key/repo/objects");
        std::fs::create_dir_all(&objects).unwrap();
        assert_never_an_extra_path(&anchors, &objects);
        let tool = root.join("tool/bin").display().to_string();
        let file = root.join("tool/file").display().to_string();
        let accepted = normalize_extra_paths(
            &json!([
                {"path": tool, "access": "ro"},
                {"path": file, "access": "rw"},
                {"path": tool, "access": "rw"},
            ]),
            &anchors,
        )
        .unwrap();
        assert_eq!(
            accepted,
            vec![
                ExtraPath {
                    path: tool.clone(),
                    access: FsAccess::Rw
                },
                ExtraPath {
                    path: file,
                    access: FsAccess::Rw
                },
            ]
        );
        let as_text = normalize_extra_paths(
            &json!(format!("[{{\"path\":\"{tool}\",\"access\":\"ro\"}}]")),
            &anchors,
        )
        .unwrap();
        assert_eq!(as_text.len(), 1);
        for clear in [json!(null), json!(""), json!("clear"), json!([])] {
            assert_eq!(normalize_extra_paths(&clear, &anchors).unwrap(), vec![]);
        }
        for (bad, why) in [
            (json!([{"path": "/", "access": "ro"}]), "root"),
            (
                json!([{"path": fake_home.display().to_string(), "access": "ro"}]),
                "home",
            ),
            (
                json!([{"path": root.display().to_string(), "access": "ro"}]),
                "ancestor",
            ),
            (
                json!([{"path": fake_home.join(".aws").display().to_string(), "access": "ro"}]),
                "never-grantable",
            ),
            (
                json!([{"path": root.join("link").display().to_string(), "access": "ro"}]),
                "canonical",
            ),
            (
                json!([{"path": root.join("missing").display().to_string(), "access": "ro"}]),
                "refused",
            ),
            (json!([{"path": "tool", "access": "ro"}]), "absolute"),
            (
                json!([{"path": format!("{tool}/"), "access": "ro"}]),
                "normalized",
            ),
            (json!([{"path": tool, "access": "exec"}]), "access"),
            (json!({"path": tool}), "array"),
        ] {
            let error = normalize_extra_paths(&bad, &anchors).unwrap_err();
            assert!(error.contains(why), "{bad}: {error}");
        }
    }

    #[test]
    fn the_socket_parent_turns_dir_grants_only_this_launchs_spool() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let fake_home = root.join("home");
        let socket = root.join("state/daemon.sock");
        let turns = socket.parent().unwrap().join("turns");
        let spool = turns.join("11111111-1111-1111-1111-111111111111");
        let record = turns.join("11111111-1111-1111-1111-111111111111.launch.json");
        let other_spool = turns.join("22222222-2222-2222-2222-222222222222");
        std::fs::create_dir_all(fake_home.join(".rsi-seed")).unwrap();
        std::fs::create_dir_all(&spool).unwrap();
        std::fs::create_dir_all(&other_spool).unwrap();
        std::fs::write(&record, "{\"fenced\":true}").unwrap();
        let anchors = HostAnchors {
            home: fake_home.clone(),
            data_dir: fake_home.join(".rsi-seed"),
            sandbox_base: fake_home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: socket.parent().map(Path::to_path_buf),
        }
        .canonicalized();

        for path in [&turns, &record, &spool, &other_spool] {
            for access in ["ro", "rw"] {
                let error = normalize_extra_paths(
                    &json!([{"path": path.display().to_string(), "access": access}]),
                    &anchors,
                )
                .unwrap_err();
                assert!(error.contains("never-grantable"), "{error}");
            }
        }

        let mut inputs = LaunchFsInputs {
            working_dir: fake_home.join(".rsi-seed/sandboxes/aaaa"),
            daemon_rw_dirs: vec![spool.clone()],
            ..LaunchFsInputs::default()
        };
        inputs.extra = vec![ExtraPath {
            path: record.display().to_string(),
            access: FsAccess::Rw,
        }];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(policy.allows(&spool.join("stdout"), FsAccess::Rw));
        assert!(!policy.allows(&record, FsAccess::Ro));
        assert!(!policy.allows(&other_spool.join("stdout"), FsAccess::Ro));
        assert!(
            policy
                .refused
                .iter()
                .any(|refused| refused.path == record && refused.source == "extra")
        );
    }

    #[test]
    fn split_database_and_socket_turns_dirs_are_both_protected_and_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let fake_home = root.join("home");
        let socket_state = root.join("run-state");
        let db_state = root.join("db-state");
        let spool = socket_state.join("turns/inv-1");
        let other_spool = socket_state.join("turns/inv-2");
        let spool_record = socket_state.join("turns/inv-1.launch.json");
        let codex_home = db_state.join("turns/codex-own");
        let other_codex = db_state.join("turns/codex-other");
        let codex_record = db_state.join("turns/codex-own.json");
        for path in [
            fake_home.join(".rsi-seed"),
            spool.clone(),
            other_spool.clone(),
            codex_home.clone(),
            other_codex.clone(),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(&spool_record, "{}").unwrap();
        std::fs::write(&codex_record, "\"Private\"").unwrap();
        let anchors = HostAnchors {
            home: fake_home.clone(),
            data_dir: fake_home.join(".rsi-seed"),
            sandbox_base: fake_home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: Some(socket_state.clone()),
        }
        .canonicalized();
        let mut inputs = LaunchFsInputs {
            working_dir: fake_home.join(".rsi-seed/sandboxes/aaaa"),
            daemon_rw_dirs: vec![spool.clone(), codex_home.clone()],
            ..LaunchFsInputs::default()
        };
        inputs.extra = vec![
            ExtraPath {
                path: spool_record.display().to_string(),
                access: FsAccess::Ro,
            },
            ExtraPath {
                path: codex_record.display().to_string(),
                access: FsAccess::Ro,
            },
        ];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(policy.allows(&spool.join("stdout"), FsAccess::Rw));
        assert!(policy.allows(&codex_home.join("sessions"), FsAccess::Rw));
        assert!(!policy.allows(&other_spool.join("stdout"), FsAccess::Ro));
        assert!(!policy.allows(&spool_record, FsAccess::Ro));
        assert!(!policy.allows(&other_codex.join("sessions"), FsAccess::Ro));
        assert!(!policy.allows(&codex_record, FsAccess::Ro));
    }

    #[test]
    fn host_anchors_protect_the_daemon_socket_parent() {
        let Some(anchors) = HostAnchors::for_this_host(PathBuf::from("/nonexistent-sandboxes"))
        else {
            return;
        };
        let socket = crate::identity::default_socket_path();
        let state = canonical_prefix(socket.parent().unwrap());
        assert_eq!(anchors.daemon_state_dir.as_deref(), Some(state.as_path()));
        let rules = never_grant(&anchors);
        assert!(never_grant_conflict(&state.join("turns/x.launch.json"), &rules).is_some());
    }

    #[test]
    fn status_summary_names_state_probe_and_residuals() {
        let status = WorkerIsolationStatus {
            mode: WorkerFsIsolationMode::Probe,
            state: "probing".into(),
            reason: None,
            os: "linux".into(),
            landlock_abi: Some(6),
            last_probe: Some(ProbeReport {
                at: "2026-11-10T00:00:00.000000000Z".into(),
                trigger: "startup".into(),
                ok: true,
                wall_ms: 42,
                cases: Vec::new(),
                missing_grants: Vec::new(),
                error: None,
            }),
            grants: Vec::new(),
            unix_sockets: Vec::new(),
            refused_grants: Vec::new(),
            missing_grants: Vec::new(),
            confined_sessions: 0,
            confined_launches: 0,
            refused_launches: 0,
            last_refusal: None,
            login_conditions: Vec::new(),
            last_fence_build_us: None,
            residuals: vec![
                RESIDUAL_USER_BUS_REACHABLE.to_string(),
                RESIDUAL_DAEMON_SOCKET_REACHABLE.to_string(),
            ],
            claim: CLAIM.into(),
        };
        assert_eq!(
            status.summary_line(),
            "probing (probe): probe green 42ms; Landlock ABI 6; confined 0 sessions, refused 0 launches; residuals: user_bus_reachable, daemon_socket_reachable"
        );
    }

    /// hub #6678: the claim never reads as a boundary while the daemon socket
    /// is reachable from the tree; it names the socket residual and its limits.
    #[test]
    fn claim_names_the_daemon_socket_residual() {
        assert!(CLAIM.contains(RESIDUAL_DAEMON_SOCKET_REACHABLE), "{CLAIM}");
        assert!(CLAIM.contains("seed-workers.slice"), "{CLAIM}");
        assert!(CLAIM.contains("not a security boundary"), "{CLAIM}");
        assert_eq!(ALWAYS_RESIDUALS, ["daemon_socket_reachable"]);
    }

    /// hub #6679: a grant below the sandbox base outside the launch's own
    /// sandbox is refused, whatever its source, and a required source among
    /// them refuses the launch.
    #[test]
    fn grants_into_another_sandbox_are_refused() {
        let home = home();
        let other = home.join(".rsi-seed/sandboxes/bbbb");
        let mut inputs = launch();
        inputs.cargo_target_dir = Some(other.join("target"));
        inputs.daemon_rw_dirs = vec![other.join(".rsi-tmp")];
        inputs.build_write_roots = vec![other.clone()];
        inputs.extra = vec![ExtraPath {
            path: other.join("src").display().to_string(),
            access: FsAccess::Rw,
        }];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        for path in [
            other.join("target"),
            other.join(".rsi-tmp"),
            other.clone(),
            other.join("src"),
        ] {
            let refused = policy
                .refused
                .iter()
                .find(|refused| refused.path == path)
                .unwrap_or_else(|| panic!("{} must be refused", path.display()));
            assert!(
                refused.reason.contains("outside this launch's own sandbox"),
                "{refused:?}"
            );
        }
        assert!(!policy.allows(&other.join("src/lib.rs"), FsAccess::Ro));
        assert!(policy.allows(&home.join(".rsi-seed/sandboxes/aaaa/src"), FsAccess::Rw));
        assert_eq!(
            policy
                .required_refusal()
                .map(|refused| refused.source.as_str()),
            Some("cargo_target")
        );
    }

    /// hub #6679: the shared `~/.claude` (or any config dir outside the
    /// sandbox) is never granted; the policy names the residual and the
    /// refusal that refuses an enforced launch.
    #[test]
    fn a_shared_provider_config_dir_is_refused_not_granted() {
        let home = home();
        let mut inputs = launch();
        inputs.provider_config_dir = Some(home.join(".claude"));
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        assert!(!policy.allows(&home.join(".claude/settings.json"), FsAccess::Ro));
        assert!(
            policy
                .residuals
                .contains(&RESIDUAL_CONFIG_DIR_SHARED.to_string())
        );
        assert_eq!(
            policy
                .required_refusal()
                .map(|refused| refused.path.clone()),
            Some(home.join(".claude"))
        );
        // No CLAUDE_CONFIG_DIR at all: nothing granted, residual named.
        inputs.provider_config_dir = None;
        inputs.provider_config_dir_shared = true;
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        assert!(
            policy
                .residuals
                .contains(&RESIDUAL_CONFIG_DIR_SHARED.to_string())
        );
        assert!(!policy.allows(&home.join(".claude.json"), FsAccess::Ro));
        // The sandbox root itself is not a config dir.
        inputs.provider_config_dir = Some(home.join(".rsi-seed/sandboxes/aaaa"));
        inputs.provider_config_dir_shared = false;
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        assert!(policy.required_refusal().is_some());
    }

    #[test]
    fn kernel_residuals_name_missing_scopes() {
        assert_eq!(
            kernel_residuals(Some(5)),
            vec![RESIDUAL_USER_BUS_REACHABLE, RESIDUAL_SIGNALS_UNSCOPED]
        );
        // ABI 6 to 8 scope signals but cannot deny a Unix connect (#6636).
        for abi in [SCOPE_MIN_ABI, 8] {
            assert_eq!(
                kernel_residuals(Some(abi)),
                vec![RESIDUAL_USER_BUS_REACHABLE]
            );
            assert!(!unix_connect_fenced(Some(abi)));
        }
        for abi in [UNIX_CONNECT_MIN_ABI, 10] {
            assert!(kernel_residuals(Some(abi)).is_empty(), "ABI {abi}");
            assert!(unix_connect_fenced(Some(abi)));
        }
        // No Landlock: nothing closes the bus.
        assert_eq!(kernel_residuals(None), vec![RESIDUAL_USER_BUS_REACHABLE]);
        assert!(!unix_connect_fenced(None));
    }

    /// hub #6636: only the explicit sockets are connectable. The daemon socket
    /// and any other exact socket a gatherer names are granted exactly (the ssh
    /// agent is never one, hub #7188 F3); a grant that would open the runtime dir
    /// (the user bus) is refused.
    #[test]
    fn socket_grants_are_exact_and_never_the_runtime_dir() {
        let home = home();
        let mut inputs = launch();
        inputs.unix_sockets = vec![
            SocketGrant {
                path: home.join(".rsi-seed/daemon.sock"),
                source: SOURCE_DAEMON_SOCKET.into(),
            },
            SocketGrant {
                path: PathBuf::from("/run/user/1000/test.socket"),
                source: "test_socket".into(),
            },
            SocketGrant {
                path: PathBuf::from("/run/user/1000"),
                source: "test_socket".into(),
            },
            SocketGrant {
                path: PathBuf::from("/"),
                source: "test_socket".into(),
            },
            SocketGrant {
                path: home.join(".rsi-seed/sandboxes"),
                source: "test_socket".into(),
            },
            SocketGrant {
                path: PathBuf::from("relative.sock"),
                source: "test_socket".into(),
            },
        ];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        let granted: Vec<_> = policy
            .unix_sockets
            .iter()
            .map(|socket| socket.path.clone())
            .collect();
        assert_eq!(
            granted,
            vec![
                home.join(".rsi-seed/daemon.sock"),
                PathBuf::from("/run/systemd/resolve"),
                PathBuf::from("/run/user/1000/test.socket"),
            ]
        );
        let refused: Vec<_> = policy
            .refused
            .iter()
            .filter(|refused| refused.source == "test_socket")
            .map(|refused| refused.path.clone())
            .collect();
        assert_eq!(refused.len(), 4, "{:?}", policy.refused);
        // The user bus and the manager's private socket are never named.
        for bus in ["/run/user/1000/bus", "/run/user/1000/systemd/private"] {
            assert!(
                !policy
                    .unix_sockets
                    .iter()
                    .any(|socket| Path::new(bus).starts_with(&socket.path)),
                "{bus}"
            );
        }
        // A refused daemon socket refuses the launch.
        let mut inputs = launch();
        inputs.unix_sockets = vec![SocketGrant {
            path: PathBuf::from("/run/user/1000"),
            source: SOURCE_DAEMON_SOCKET.into(),
        }];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        assert!(policy.required_refusal().is_some());
    }

    /// hub #6679: anchors are canonical, so a symlinked home still matches
    /// the canonical grants (never-grant rules, extra-path checks).
    #[cfg(unix)]
    #[test]
    fn anchors_are_canonicalized_through_a_symlinked_home() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let real = root.join("real-home");
        std::fs::create_dir_all(real.join(".aws")).unwrap();
        std::os::unix::fs::symlink(&real, root.join("link-home")).unwrap();
        let link = root.join("link-home");
        let anchors = HostAnchors {
            home: link.clone(),
            data_dir: link.join(".rsi-seed"),
            sandbox_base: link.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        }
        .canonicalized();
        assert_eq!(anchors.home, real);
        assert_eq!(
            anchors.data_dir,
            real.join(".rsi-seed"),
            "missing tail kept"
        );
        assert_eq!(anchors.sandbox_base, real.join(".rsi-seed/sandboxes"));
        let rules = never_grant(&anchors);
        assert!(never_grant_conflict(&real.join(".aws/credentials"), &rules).is_some());
        let error = normalize_extra_paths(
            &json!([{"path": real.join(".aws").display().to_string(), "access": "ro"}]),
            &anchors,
        )
        .unwrap_err();
        assert!(error.contains("never-grantable"), "{error}");
        assert_eq!(
            canonical_prefix(Path::new("relative/x")),
            PathBuf::from("relative/x")
        );
    }

    /// hub #6921: the operator's `~/.claude`, `~/.claude.json` and the
    /// daemon's own `CLAUDE_CONFIG_DIR` are refused as extra paths, read only
    /// or read-write, whole or in part.
    #[cfg(unix)]
    #[test]
    fn the_operator_claude_config_is_never_an_extra_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let cfg = root.join("claude-cfg");
        for path in [&home.join(".claude/commands"), &cfg] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(home.join(".claude.json"), "{}").unwrap();
        std::fs::write(home.join(".claude/settings.json"), "{}").unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: Some(cfg.clone()),
            codex_home: None,
            daemon_state_dir: None,
        };
        for path in [
            home.join(".claude"),
            home.join(".claude/commands"),
            home.join(".claude/settings.json"),
            home.join(".claude.json"),
            cfg,
        ] {
            for access in ["ro", "rw"] {
                let error = normalize_extra_paths(
                    &json!([{"path": path.display().to_string(), "access": access}]),
                    &anchors,
                )
                .unwrap_err();
                assert!(error.contains("never-grantable"), "{error}");
            }
        }
    }

    /// hub #6679: one extra-path list applies to every launch, so nothing
    /// below the sandbox base is accepted.
    #[cfg(unix)]
    #[test]
    fn an_extra_path_below_the_sandbox_base_is_refused_at_write_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let other = home.join(".rsi-seed/sandboxes/bbbb");
        std::fs::create_dir_all(&other).unwrap();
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
        let error = normalize_extra_paths(
            &json!([{"path": other.display().to_string(), "access": "rw"}]),
            &anchors,
        )
        .unwrap_err();
        assert!(error.contains("below the sandbox base"), "{error}");
    }

    fn assert_never_an_extra_path(anchors: &HostAnchors, path: &Path) {
        for access in ["ro", "rw"] {
            let error = normalize_extra_paths(
                &json!([{"path": path.display().to_string(), "access": access}]),
                anchors,
            )
            .unwrap_err();
            assert!(
                error.contains("never-grantable"),
                "{} {access}: {error}",
                path.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn credential_classes_of_7697_are_never_an_extra_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let codex_home = root.join("codex-op");
        let files = [
            ".yarnrc",
            ".yarnrc.yml",
            ".pypirc",
            ".config/pip/pip.conf",
            ".git-credentials",
            ".pgpass",
            ".cargo/credentials.toml",
            ".cargo/credentials",
            ".codex/auth.json",
            ".gemini/oauth_creds.json",
            ".config/containers/auth.json",
            ".m2/settings.xml",
        ];
        for name in files {
            let path = home.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "synthetic\n").unwrap();
        }
        std::fs::create_dir_all(home.join(".cargo/registry")).unwrap();
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::write(codex_home.join("auth.json"), "{}").unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: Some(codex_home.clone()),
            daemon_state_dir: None,
        };
        for name in files {
            assert_never_an_extra_path(&anchors, &home.join(name));
        }
        for class in [
            ".config/pip",
            ".codex",
            ".gemini",
            ".config/containers",
            ".m2",
        ] {
            assert_never_an_extra_path(&anchors, &home.join(class));
        }
        assert_never_an_extra_path(&anchors, &home.join(".cargo"));
        assert_never_an_extra_path(&anchors, &codex_home);
        assert_never_an_extra_path(&anchors, &codex_home.join("auth.json"));
        let registry = home.join(".cargo/registry").display().to_string();
        let accepted =
            normalize_extra_paths(&json!([{"path": registry, "access": "ro"}]), &anchors).unwrap();
        assert_eq!(accepted.len(), 1);
    }

    // #9517 blocker 5: the fence once protected the harness's home because it
    // was this daemon's data dir. The old harness's property is never granted
    // now by what it is, whatever asks: an extra path, `PATH`, a cargo target.
    #[test]
    fn nothing_of_the_old_harness_is_ever_granted() {
        let home = home();
        let anchors = anchors(&home);
        let rules = never_grant_beside(
            &anchors,
            &crate::identity::old_harness::Property::for_user_homes(std::slice::from_ref(&home)),
        );
        for refused in [
            "/home/op/.rsi",
            "/home/op/.rsi/rsi.db",
            "/home/op/.rsi/daemon.sock",
            "/home/op/.rsi/vault/x",
            "/home/op/.rsi/backups",
            "/home/op/.rsi/turns/inv",
            "/home/op/.rsi/install",
            "/home/op/.rsi/bin",
            "/home/op/.rsi/sandboxes/cccc/src",
            "/home/op/rsi",
            "/home/op/rsi/crates",
            "/home/op/.cargo/shared-target/debug",
            "/srv/rsi-build",
            "/srv/rsi-build/build-targets/rsi-build-1",
            "/srv",
            "/home/op/.cargo",
        ] {
            assert!(
                never_grant_conflict(Path::new(refused), &rules).is_some(),
                "{refused} would be granted"
            );
        }
        // Through every door of a launch: `PATH`, the cargo target, an extra path.
        let mut inputs = launch();
        inputs.path_dirs = vec![
            PathBuf::from("/usr/bin"),
            home.join(".rsi/install"),
            home.join(".rsi/bin"),
        ];
        inputs.cargo_target_dir = Some(home.join(".cargo/shared-target"));
        inputs.extra = vec![ExtraPath {
            path: "/home/op/.rsi/sandboxes/cccc".into(),
            access: FsAccess::Rw,
        }];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        for grant in &policy.grants {
            assert!(
                !grant.path.starts_with("/home/op/.rsi/")
                    && !grant.path.starts_with("/home/op/rsi")
                    && !grant.path.starts_with("/srv/rsi-build"),
                "granted {}",
                grant.path.display()
            );
        }
        for source in ["path", "cargo_target", "extra"] {
            assert!(
                policy
                    .refused
                    .iter()
                    .any(|refused| refused.source == source),
                "no refusal recorded for {source}: {:?}",
                policy.refused
            );
        }
        // The seed's own tree beside it is granted as before.
        assert!(
            policy
                .grants
                .iter()
                .any(|grant| grant.path == inputs.working_dir)
        );
    }

    // #9517 follow-up: a socket grant asked the wide-directory list only, so a
    // socket of the old harness passed where a file grant there was refused.
    #[test]
    fn a_socket_of_the_old_harness_is_never_granted() {
        let home = home();
        let mut inputs = launch();
        inputs.unix_sockets = vec![
            SocketGrant {
                path: home.join(".rsi/daemon.sock"),
                source: SOURCE_DAEMON_SOCKET.into(),
            },
            SocketGrant {
                path: home.join(".rsi"),
                source: "test_socket".into(),
            },
            SocketGrant {
                path: home.join(".rsi/sandboxes/cccc/x.sock"),
                source: "test_socket".into(),
            },
            SocketGrant {
                path: home.join(".rsi-seed/daemon.sock"),
                source: SOURCE_DAEMON_SOCKET.into(),
            },
        ];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors(&home));
        assert!(
            policy
                .unix_sockets
                .iter()
                .all(|socket| !socket.path.starts_with(home.join(".rsi"))),
            "{:?}",
            policy.unix_sockets
        );
        assert!(
            policy
                .unix_sockets
                .iter()
                .any(|socket| socket.path == home.join(".rsi-seed/daemon.sock"))
        );
        assert_eq!(
            policy
                .refused
                .iter()
                .filter(|refused| refused.reason.contains("old harness"))
                .count(),
            3,
            "{:?}",
            policy.refused
        );
    }

    // #9517 follow-up: the fixed rules name the listed roots; an old home that
    // was moved or renamed is known only by what it holds.
    #[test]
    fn a_moved_old_home_is_never_granted_either() {
        let scratch = tempfile::Builder::new()
            .prefix("seed-fence-")
            .tempdir_in("/tmp")
            .expect("scratch");
        let user = scratch.path().canonicalize().expect("canonical").join("u");
        let moved = user.join("elsewhere");
        std::fs::create_dir_all(moved.join("sandboxes/x")).expect("moved");
        std::fs::write(moved.join("rsi.db"), b"").expect("marker");
        let anchors = anchors(&user);
        let mut inputs = launch();
        inputs.working_dir = user.join(".rsi-seed/sandboxes/aaaa");
        inputs.cargo_target_dir = None;
        inputs.extra = vec![ExtraPath {
            path: moved.join("sandboxes/x").display().to_string(),
            access: FsAccess::Ro,
        }];
        inputs.path_dirs = vec![moved.join("install")];
        inputs.unix_sockets = vec![SocketGrant {
            path: moved.join("daemon.sock"),
            source: "test_socket".into(),
        }];
        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(
            policy
                .grants
                .iter()
                .all(|grant| !grant.path.starts_with(&moved)),
            "{:?}",
            policy.grants
        );
        assert!(
            policy
                .unix_sockets
                .iter()
                .all(|socket| !socket.path.starts_with(&moved))
        );
        for source in ["extra", "path", "test_socket"] {
            assert!(
                policy
                    .refused
                    .iter()
                    .any(|refused| refused.source == source
                        && refused.reason.contains("old harness")),
                "{source}: {:?}",
                policy.refused
            );
        }
        assert!(
            normalize_extra_paths(
                &serde_json::json!([{"path": moved.join("sandboxes/x"), "access": "ro"}]),
                &anchors
            )
            .is_err()
        );
    }

    // #9618: verify cargo_ro and cargo_rw_files emit only probed cargo_home grants and never credentials.
    #[test]
    fn cargo_home_grants_emit_only_probed_children_and_refuse_credentials() {
        let home = home();
        let anchors = anchors(&home);
        let mut inputs = launch();
        inputs.cargo_ro = vec![
            home.join(".cargo/registry"),
            home.join(".cargo/config.toml"),
            home.join(".cargo/credentials.toml"),
            home.join(".cargo/credentials"),
        ];
        inputs.cargo_rw_files = vec![home.join(".cargo/.package-cache")];

        let policy = SessionFsPolicy::for_launch(&inputs, &anchors);
        assert!(policy.allows(&home.join(".cargo/.package-cache"), FsAccess::Rw));
        assert!(policy.allows(&home.join(".cargo/registry/index"), FsAccess::Ro));
        assert!(!policy.allows(&home.join(".cargo/registry/index"), FsAccess::Rw));
        assert!(policy.allows(&home.join(".cargo/config.toml"), FsAccess::Ro));
        assert!(!policy.allows(&home.join(".cargo/config.toml"), FsAccess::Rw));
        assert!(!policy.allows(&home.join(".cargo/config"), FsAccess::Ro));
        assert!(!policy.allows(&home.join(".cargo/credentials.toml"), FsAccess::Ro));
        assert!(!policy.allows(&home.join(".cargo/credentials"), FsAccess::Ro));
        let cargo_grants: Vec<_> = policy
            .grants
            .iter()
            .filter(|grant| grant.source == "cargo_home")
            .map(|grant| (grant.path.clone(), grant.access))
            .collect();
        assert_eq!(
            cargo_grants,
            vec![
                (home.join(".cargo/.package-cache"), FsAccess::Rw),
                (home.join(".cargo/config.toml"), FsAccess::Ro),
                (home.join(".cargo/registry"), FsAccess::Ro),
            ]
        );
        for cred in [
            home.join(".cargo/credentials.toml"),
            home.join(".cargo/credentials"),
        ] {
            assert!(
                policy
                    .refused
                    .iter()
                    .any(|refused| refused.path == cred && refused.source == "cargo_home"),
                "expected refusal for {}",
                cred.display()
            );
        }
    }
}
