//! The seed's identity: every name it is known by and the one root its state
//! lives under (#9516).
//!
//! Three things live here and nowhere else:
//! - the names (home, database, socket, daemon and command line, environment
//!   prefix, slices and units, branch prefix, helper binaries). A later rename
//!   is an edit of the constants below, plus the token rename the static check
//!   `crates/rsi-common/tests/seed_names.rs` names when it fails;
//! - the home: [`home`] is the only function that resolves it, so a binary
//!   cannot find a state directory without passing the refusal of
//!   [`check_home`];
//! - what the old harness looks like ([`old_harness`]), which the seed needs
//!   only to refuse it.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use sha2::Digest;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

/// The directory name under the user's home for all of the seed's state.
pub const HOME_DIR_NAME: &str = ".rsi-seed";

/// A project's own configuration directory inside its repository
/// (`.rsi/project.toml`, `.rsi/jobs.toml`, `.rsi/skills.json`). It is the
/// project's, not the harness's state, so the seed keeps reading it under the
/// name projects already use. It is a different thing from
/// [`old_harness::HOME_DIR_NAME`] although the two are spelled alike.
pub const PROJECT_CONFIG_DIR_NAME: &str = ".rsi";

/// [`PROJECT_CONFIG_DIR_NAME`] as a path prefix.
pub const PROJECT_CONFIG_DIR_PREFIX: &str = ".rsi/";

/// A project's verification and settlement profile, relative to its root.
pub const PROJECT_PROFILE_PATH: &str = ".rsi/project.toml";

/// A project's declared job recipes, relative to its root.
pub const PROJECT_JOBS_PATH: &str = ".rsi/jobs.toml";

/// The per-project configuration filename.
pub const PROJECT_CONFIG_FILENAME: &str = "RSI.md";

/// The daemon binary name.
pub const DAEMON_BINARY: &str = "seedd";

/// The command-line binary name.
pub const CLI_BINARY: &str = "seed";

/// The SQLite database filename inside the home.
pub const DB_FILENAME: &str = "seed.db";

/// The daemon socket filename inside the home.
pub const SOCKET_FILENAME: &str = "daemon.sock";

/// Per-start operator credential in the seed home.
pub const OPERATOR_KEY_FILENAME: &str = "daemon.operator-key";

/// Prefix of every environment variable the seed owns.
pub const ENV_PREFIX: &str = "SEED_";

/// The one environment override of the home (the other is a binary's flag).
pub const ENV_HOME: &str = "SEED_HOME";

/// Environment variable for the daemon socket path.
pub const ENV_SOCKET: &str = "SEED_SOCKET";

/// Environment variable for an isolated daemon socket override; it wins over
/// [`ENV_SOCKET`].
pub const ENV_DAEMON_SOCKET_PATH: &str = "SEED_DAEMON_SOCKET_PATH";

/// Environment variable for the session ID (injected into provider subprocesses).
pub const ENV_SESSION_ID: &str = "SEED_SESSION_ID";

/// Non-secret durable model invocation correlation for structured producers.
/// This value grants no authority; daemon import re-derives it from SQLite.
/// The bounded job a process belongs to.
pub const ENV_JOB_ID: &str = "SEED_JOB_ID";
pub const ENV_MODEL_INVOCATION_ID: &str = "SEED_MODEL_INVOCATION_ID";

/// Non-secret ownership namespace shared by every external process launched
/// by one daemon socket/database domain.
///
/// Unlike Session and model-invocation IDs, this value is not copied from
/// SQLite and therefore prevents a copied database with overlapping UUIDs from
/// granting one daemon authority over another daemon's children. It is an
/// ownership marker, not an authentication credential.
pub const ENV_PROCESS_OWNERSHIP_NAMESPACE: &str = "SEED_PROCESS_OWNERSHIP_NAMESPACE";

/// Leading tag of a process-ownership namespace value.
pub const PROCESS_OWNER_TAG: &str = "seed-process-owner-v1";

static PROCESS_OWNERSHIP_NAMESPACE: OnceLock<String> = OnceLock::new();

/// Environment variable for the per-session authority token. Minted by the
/// daemon at launch, injected into provider subprocesses, and read by the
/// [`HELPER_RPC`] helper to attach `RpcRequest.session_token`. Never typed into
/// `--params`: it must ride the transport-only field so it never lands in
/// persisted request params.
pub const ENV_SESSION_TOKEN: &str = "SEED_SESSION_TOKEN";

/// The systemd user slice that is the parent of the seed's other slices (the
/// dash in a slice name encodes its parent).
pub const SLICE_PARENT: &str = "seed.slice";

/// The systemd user slice every worker scope runs in.
pub const SLICE_WORKERS: &str = "seed-workers.slice";

/// The systemd user slice every build and test unit runs in.
pub const SLICE_BUILD: &str = "seed-build.slice";

/// What every slice name of the seed starts with.
pub const SLICE_STEM: &str = "seed";

/// What every unit the seed starts (scope, job, slice below the parent) is
/// named after: the leading part of a cgroup path component it owns.
pub const UNIT_NAME_STEM: &str = "seed-";

/// Leading part of a worker scope's unit name.
pub const WORKER_UNIT_PREFIX: &str = "seed-worker-";

/// Leading part of a job unit's name.
pub const JOB_UNIT_PREFIX: &str = "seed-job-";

/// Leading part of a lander or compile-probe scope's unit name.
pub const LANDER_UNIT_PREFIX: &str = "seed-lander-";

/// The seed daemon's own service unit, which the scopes it starts are part of.
pub const DAEMON_UNIT: &str = "seedd.service";

/// Default first component of a sandbox branch (`seed/<session id>`).
pub const BRANCH_PREFIX: &str = "seed";

/// Root of the private ref namespaces the seed keeps in a project repository.
pub const PRIVATE_REF_ROOT: &str = "refs/seed/";

/// The branch namespace the store's source-worktree settlement tables accept.
///
/// It is NOT the seed's branch prefix, and that is a known gap (#9516): the
/// tables' `source_ref` CHECK constraint is part of the V94 settlement catalog,
/// which the V95 migration pins byte for byte, so it cannot be renamed here.
/// Until a new migration relaxes the constraint, cohort settlement refuses a
/// seed sandbox branch (`refs/heads/seed/...`) at this validator instead of at
/// SQLite. Nothing in the seed creates a branch under this prefix.
pub const SETTLEMENT_SOURCE_REF_PREFIX: &str = "refs/heads/rsi/";

/// How a worker scope's unit name is spelled inside the store, in place of
/// [`WORKER_UNIT_PREFIX`] (#9517).
///
/// The released V169 migration constrains `provider_turn_custody.worker_scope`
/// to this spelling, and a released migration is not edited. Until the seed's
/// schema has its own baseline, the store's accessor writes a scope with this
/// prefix and reads it back with the seed's (`provider_turn_custody.rs`), so
/// no code outside that accessor sees it. It names no unit: nothing is started,
/// looked up or stopped under it, and the scope kill refuses every name that
/// does not start with [`WORKER_UNIT_PREFIX`].
pub const STORED_WORKER_SCOPE_PREFIX: &str = "rsi-worker-";

/// The agent control client, looked up only beside the running executable.
pub const HELPER_RPC: &str = "seed-rpc";

/// The agent MCP server, looked up only beside the running executable.
pub const HELPER_AGENT_MCP: &str = "seed-agent-mcp";

// #9635: MCP server name under which Seed providers register the agent gateway.
pub const MCP_SERVER_NAME: &str = "seed-agent";

/// The turn shim, looked up only beside the running executable.
pub const HELPER_TURN_SHIM: &str = "seed-turn-shim";

/// The compiler wrapper, looked up only beside the running executable.
pub const HELPER_BUILD_RUSTC: &str = "seed-build-rustc";

/// The repository guard, looked up only in the home's install directory.
pub const HELPER_REPO_GUARD: &str = "seed-repo-guard";

/// The worker-scope limits snapshot inside the home. Its name differs from the
/// old harness's `rsid-scope.env`, which is one of the entries an old home is
/// recognised by ([`old_harness::HOME_MARKERS`]).
pub const SCOPE_SNAPSHOT_FILENAME: &str = "seedd-scope.env";

/// Directory inside the home that holds installed binaries.
pub const INSTALL_DIR_NAME: &str = "install";

/// Exit status of a binary that refuses its home ([`home`]): `EX_CONFIG`.
pub const HOME_REFUSAL_EXIT_CODE: i32 = 78;

/// The tool server's argument naming the file that keeps why it refused to
/// start ([`HOME_REFUSAL_EXIT_CODE`]).
pub const REFUSAL_RECORD_ARG: &str = "--refusal-record";

/// That file's name, in the session's temporary directory.
pub const REFUSAL_RECORD_FILENAME: &str = "tool-server-refusal";

/// Keep `line` in the file a tool server's launch named after
/// [`REFUSAL_RECORD_ARG`]: a provider keeps none of its tool server's stderr.
/// Only a new file is written, so a link planted at the name is not followed.
fn record_refusal(line: &str) {
    let mut args = std::env::args_os().skip_while(|arg| arg != REFUSAL_RECORD_ARG);
    if let Some(path) = args.nth(1).map(PathBuf::from)
        && check_not_old_harness(&path).is_ok()
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// Every refusal of this module ends here: the reason on one line of stderr,
/// and in the launch's record.
fn refuse_start(reason: impl std::fmt::Display) -> ! {
    let line = format!("{CLI_BINARY}: refusing to start: {reason}").replace(char::is_control, " ");
    eprintln!("{line}");
    record_refusal(&line);
    std::process::exit(HOME_REFUSAL_EXIT_CODE);
}

/// Whether this build carries the test seam. A test-seam build never resolves
/// the default home under the user's home directory (see [`home`]).
pub const TEST_SEAM_BUILD: bool = cfg!(any(test, feature = "test-seam"));

/// What the old harness looks like. The seed never uses any of this to find
/// state or to run something: it is read only to refuse ([`check_home`]), to
/// answer "not set" for the old harness's variables ([`env_var`]) and to keep
/// them out of the processes it starts ([`old_harness::inherited_env_names`]).
pub mod old_harness;

/// Environment variable for the pipeline-agent role.
pub const ENV_CLAUDE_AGENT_ROLE: &str = "CLAUDE_AGENT_ROLE";

/// Environment variable for the per-session cargo build scratch directory
/// (issue #25). Not a seed-invented variable: this is cargo's own
/// `CARGO_TARGET_DIR`, stamped into sandboxed provider subprocess envs so
/// every `cargo` invocation a worker runs lands its build artifacts inside
/// the session's sandbox root (disk-backed, reclaimed with the sandbox)
/// instead of an improvised `/tmp` path on a size-limited tmpfs. Tmpfs
/// exhaustion surfaces as spurious `SQLITE_IOERR_WRITE` test failures that
/// masquerade as real defects; placement is the durable fix.
pub const ENV_CARGO_TARGET_DIR: &str = "CARGO_TARGET_DIR";

/// Environment variable for a session's daemon-authenticated temporary
/// directory. Sandboxed provider and Harness processes receive this alongside
/// [`ENV_CARGO_TARGET_DIR`]; non-sandboxed launches retain their ambient value.
pub const ENV_TMPDIR: &str = "TMPDIR";

/// Git's repository-discovery ceiling, stamped beside [`ENV_TMPDIR`] (#901).
/// The session TMPDIR (`<sandbox>/.rsi-tmp`, #6091) lies inside the sandbox
/// worktree, so without it a `git` run in a temporary directory that is not
/// (yet) a repository discovers the sandbox, its real `origin` and its shared
/// `refs/remotes/origin/*`. The value is the temp root itself, never its parent
/// (that is the worktree): Git stops before the ceiling only for a working
/// directory below it, so the sandbox root, its subdirectories and every
/// repository created inside the temp root are found as before. Job units set
/// the same ceiling at their own TMPDIR (#2612).
pub const ENV_GIT_CEILING_DIRECTORIES: &str = "GIT_CEILING_DIRECTORIES";

/// Directory name (under a session's sandbox root) that the daemon
/// designates as the session's cargo build scratch via
/// [`ENV_CARGO_TARGET_DIR`]. Kept as a named constant so the launch-time
/// stamping and the terminal build-cache reclamation sweep can never drift
/// apart on the path they own.
pub const SANDBOX_BUILD_CACHE_DIR_NAME: &str = "target";

/// #6091: directory name under a session's sandbox root holding its [`ENV_TMPDIR`] where `sun_path` is not length-limited.
pub const SESSION_TEMP_DIR_NAME: &str = ".rsi-tmp";

/// #8750: base of the short macOS session temp root; `sun_path` holds only 104 bytes.
pub const MACOS_SESSION_TEMP_BASE: &str = "/tmp";

/// #8750: whether [`session_temp_root`] places the temp root outside the sandbox root, created and reclaimed on its own.
pub const SESSION_TEMP_IS_EXTERNAL: bool = cfg!(target_os = "macos");

const SESSION_TEMP_DIGEST_DIGITS: usize = 24;

/// #8750: a session's [`ENV_TMPDIR`]: `<root>/.rsi-tmp`, or on macOS [`external_session_temp_root`] so a 40-byte socket name fits.
pub fn session_temp_root(root: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        external_session_temp_root(&std::env::temp_dir(), root) // LOCAL ONLY
    } else {
        root.join(SESSION_TEMP_DIR_NAME)
    }
}

/// #8750: `<base>/rsi-tmp-<digest of root>`: one short, unshared directory per sandbox root, never guessed by truncation.
pub fn external_session_temp_root(base: &Path, root: &Path) -> PathBuf {
    let digest = sha2::Sha256::digest(root.as_os_str().as_encoded_bytes());
    base.join(format!(
        "rsi-tmp-{}",
        &hex::encode(digest)[..SESSION_TEMP_DIGEST_DIGITS]
    ))
}

/// Why a binary refuses its home ([`check_home`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeRefusal {
    /// No home can be named: no override and no user home directory.
    Unresolvable(String),
    /// The path is not absolute or steps upward (`..`).
    NotPlain(PathBuf),
    /// The home is an old harness home.
    OldHome { home: PathBuf, old: PathBuf },
    /// The home lies inside an old harness home.
    InsideOldHome { home: PathBuf, old: PathBuf },
    /// The home contains an old harness home.
    ContainsOldHome { home: PathBuf, old: PathBuf },
    /// The socket is the old daemon's (it lies in an old harness home).
    OldSocket { socket: PathBuf, old: PathBuf },
    /// The home lies in, or holds, other property of the old harness (its
    /// repository checkout, shared cargo target or build volume).
    OldProperty { home: PathBuf, owner: PathBuf },
    /// A second, different home was asked for in one process.
    AlreadyBound { bound: PathBuf, asked: PathBuf },
}

impl std::fmt::Display for HomeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unresolvable(why) => write!(f, "no seed home can be resolved: {why}"),
            Self::NotPlain(path) => {
                write!(f, "{} is not an absolute path without `..`", path.display())
            }
            Self::OldHome { home, old } => write!(
                f,
                "the seed home {} is the old harness's home {}",
                home.display(),
                old.display()
            ),
            Self::InsideOldHome { home, old } => write!(
                f,
                "the seed home {} lies inside the old harness's home {}",
                home.display(),
                old.display()
            ),
            Self::ContainsOldHome { home, old } => write!(
                f,
                "the seed home {} contains the old harness's home {}",
                home.display(),
                old.display()
            ),
            Self::OldProperty { home, owner } => write!(
                f,
                "the seed home {} overlaps the old harness's property {}",
                home.display(),
                owner.display()
            ),
            Self::OldSocket { socket, old } => write!(
                f,
                "the socket {} belongs to the old harness's home {}",
                socket.display(),
                old.display()
            ),
            Self::AlreadyBound { bound, asked } => write!(
                f,
                "the seed home is already {} in this process; {} was asked for",
                bound.display(),
                asked.display()
            ),
        }
    }
}

impl std::error::Error for HomeRefusal {}

/// The home and socket one process uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    pub home: PathBuf,
    pub socket: PathBuf,
}

static BOUND: OnceLock<Bound> = OnceLock::new();

/// `path` made absolute without touching the filesystem; `..` is refused
/// because a lexical comparison cannot see through it.
fn plain_absolute(path: &Path) -> Result<PathBuf, HomeRefusal> {
    let absolute =
        std::path::absolute(path).map_err(|_| HomeRefusal::NotPlain(path.to_path_buf()))?;
    if absolute
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(HomeRefusal::NotPlain(path.to_path_buf()));
    }
    Ok(absolute)
}

use old_harness::resolved;

/// The directories a user's home may be: the passwd entry's (by the name
/// service and by the passwd file) and `HOME`'s. The passwd entry is read so
/// that a redirected `HOME` cannot hide the old home.
fn user_homes() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    #[cfg(unix)]
    if let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::current())
        && !user.dir.as_os_str().is_empty()
    {
        homes.push(user.dir);
    }
    for home in dirs::home_dir()
        .into_iter()
        .chain(old_harness::user_homes())
    {
        if !homes.contains(&home) {
            homes.push(home);
        }
    }
    homes
}

static OLD_HARNESS_PROPERTY: OnceLock<old_harness::Property> = OnceLock::new();

/// The old harness's property on this host ([`old_harness::Property`]): what
/// every guard, fence, prune and kill path of the seed asks before it acts
/// (invariant part 2 of #9517).
///
/// A test build takes off the list exactly the roots the test process itself
/// lives in (its temporary directory, working directory and executable),
/// because a test job of this tree runs inside an old harness sandbox. A
/// production build takes nothing off.
#[must_use]
pub fn old_harness_property() -> &'static old_harness::Property {
    OLD_HARNESS_PROPERTY.get_or_init(|| {
        let property = old_harness::Property::for_user_homes(&user_homes());
        #[cfg(any(test, feature = "test-seam"))]
        let property = property.without_what_holds(
            &[
                Some(std::env::temp_dir()),
                std::env::current_dir().ok(),
                std::env::current_exe().ok(),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
        );
        property
    })
}

/// A path the seed will not use because the old harness owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignPath {
    /// The path asked for.
    pub path: PathBuf,
    /// The root of the old harness's property it is, lies inside or holds.
    pub owner: PathBuf,
}

impl std::fmt::Display for ForeignPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} belongs to the old harness ({}); the seed does not write, prune or grant it",
            self.path.display(),
            self.owner.display()
        )
    }
}

impl std::error::Error for ForeignPath {}

/// `Ok` unless `path` is, lies inside or holds property of the old harness
/// ([`old_harness_property`]). A relative path is read from the working
/// directory. Every path a prune, reclaim or delete pass is rooted at passes
/// this first.
///
/// # Errors
/// The [`ForeignPath`] naming the owning root.
pub fn check_not_old_harness(path: &Path) -> Result<(), ForeignPath> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match old_harness_property().overlaps(&absolute) {
        None => Ok(()),
        Some(owner) => Err(ForeignPath {
            path: path.to_path_buf(),
            owner,
        }),
    }
}

/// `std::fs::remove_dir_all` for a tree the seed deletes (#9517): the delete is
/// refused, with `PermissionDenied` and nothing removed, when `path` is, lies
/// inside or holds property of the old harness.
///
/// This is how a recursive delete in the tree is forced to ask: the static
/// check (`crates/rsi-common/tests/seed_names.rs`) lists every file that
/// still calls the standard function directly, a file not on that list fails
/// it, and the list only shrinks.
///
/// # Errors
/// The refusal, or the error of the delete itself.
pub fn remove_dir_all_owned(path: &Path) -> std::io::Result<()> {
    remove_dir_all_beside(path, old_harness_property())
}

/// [`remove_dir_all_owned`] beside a stated list of the old harness's property.
///
/// # Errors
/// The refusal, or the error of the delete itself.
pub fn remove_dir_all_beside(
    path: &Path,
    old_harness: &old_harness::Property,
) -> std::io::Result<()> {
    let absolute = std::path::absolute(path)?;
    if let Some(owner) = old_harness.overlaps(&absolute) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            ForeignPath {
                path: path.to_path_buf(),
                owner,
            },
        ));
    }
    std::fs::remove_dir_all(path)
}

/// A path-valued variable of the seed (`SEED_SANDBOX_BASE`, `SEED_SPILL_DIR`
/// and the other per-subtree overrides), read through [`env_var_os`]. A value
/// that is, lies inside or holds property of the old harness ends the process
/// with [`HOME_REFUSAL_EXIT_CODE`], as a refused home does: there is no path
/// on which such a value is returned. Unset or empty is `None`.
#[must_use]
pub fn env_path(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from(nonempty_os(name)?);
    if let Err(refusal) = check_not_old_harness(&path) {
        refuse_start(format_args!("{name}: {refusal}"));
    }
    Some(path)
}

// #9615: check both an explicit socket's resolved target and its own parent-resolved
// #9615: path against old-harness property while keeping the final component unresolved.
fn check_explicit_socket(socket: &Path, user_homes: &[PathBuf]) -> Result<PathBuf, HomeRefusal> {
    let path = plain_absolute(socket)?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(HomeRefusal::NotPlain(path));
    };
    let socket = resolved(parent).join(name);
    let target = resolved(&socket);
    let property = old_harness::Property::for_user_homes(user_homes);
    for path in std::iter::once(&target).chain((target != socket).then_some(&socket)) {
        if let Some(old) = old_home_of(path, user_homes)
            .map(|(old, _)| old)
            .or_else(|| property.overlaps(path))
        {
            return Err(HomeRefusal::OldSocket {
                socket: path.clone(),
                old,
            });
        }
    }
    Ok(socket)
}

/// A socket path a binary was handed explicitly (a flag or an argument),
/// checked as [`check_home`] checks the socket of the environment.
///
/// # Errors
/// [`HomeRefusal::OldSocket`] when it lies in the old harness's property.
pub fn check_socket(socket: &Path) -> Result<PathBuf, HomeRefusal> {
    check_explicit_socket(socket, &user_homes())
}

/// [`old_harness::enter_process`]: the first statement of every `main` in the
/// tree (`crates/rsi-common/tests/seed_names.rs` walks the binaries). It
/// passes the name service's answer for the user's home, and it refuses a
/// binary that carries the test seam outside a test
/// ([`test_seam_binary_may_run`]).
pub fn enter_process() -> &'static old_harness::Disinherited {
    if !test_seam_binary_may_run(TEST_SEAM_BUILD, |name| std::env::var_os(name).is_some()) {
        refuse_start(format_args!(
            "this binary was built with the test seam (a `cargo test` or `cargo build \
             --all-targets` build): its default home is a temporary directory and its home is \
             not checked. Build it with `cargo build --bin <name>` or `--release`; a test that \
             runs it sets {ENV_TEST_SEAM_BINARY}."
        ));
    }
    old_harness::enter_process_knowing(&user_homes(), record_refusal)
}

/// What a test sets for a binary it starts with a cleared environment, so that
/// a test-seam build of the binary runs ([`test_seam_binary_may_run`]).
pub const ENV_TEST_SEAM_BINARY: &str = "SEED_TEST_SEAM_BINARY";

/// Variables Cargo and nextest set for a test process and everything it
/// starts.
const TEST_RUN_MARKERS: [&str; 3] = ["CARGO_MANIFEST_DIR", "NEXTEST", ENV_TEST_SEAM_BINARY];

/// Whether a binary may run: always for a plain build; for a build that
/// carries the test seam only inside a test run (#9517). A debug
/// `cargo build --all-targets` or `cargo test --workspace` unifies the seam
/// into the binaries it builds, and such a binary run by hand would use an
/// unchecked temporary home.
#[must_use]
pub fn test_seam_binary_may_run(seam: bool, is_set: impl Fn(&str) -> bool) -> bool {
    !seam || TEST_RUN_MARKERS.iter().any(|name| is_set(name))
}

/// This process's environment as a child may have it
/// ([`old_harness::env_for_child`]), against this host's list.
#[must_use]
pub fn env_for_child() -> Vec<(OsString, OsString)> {
    old_harness::env_for_child(old_harness_property())
}

/// The old harness home `path` is, lies inside or (for `contains`) holds.
fn old_home_of(path: &Path, user_homes: &[PathBuf]) -> Option<(PathBuf, std::cmp::Ordering)> {
    use std::cmp::Ordering::{Equal, Greater, Less};
    // By name: `<user home>/.rsi`, whether or not it exists or can be read.
    for user_home in user_homes {
        let old = resolved(&user_home.join(old_harness::HOME_DIR_NAME));
        if path == old {
            return Some((old, Equal));
        }
        if path.starts_with(&old) {
            return Some((old, Less));
        }
        if old.starts_with(path) {
            return Some((old, Greater));
        }
    }
    // By content: the directory or one above it holds an old home's markers.
    for ancestor in path.ancestors() {
        if old_harness::looks_like_home(ancestor) {
            let order = if ancestor == path { Equal } else { Less };
            return Some((ancestor.to_path_buf(), order));
        }
    }
    // By content, one level down: a directory directly inside holds them.
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let child = entry.path();
            if child.is_dir() && old_harness::looks_like_home(&child) {
                return Some((child, Greater));
            }
        }
    }
    None
}

/// The refusal of invariant (f) of #9516: `home` must not be an old harness
/// home, lie inside one or contain one, and `socket` must not lie in one. An
/// old home is recognised by its place (`<user home>/.rsi` for each of
/// `user_homes`) and by what it holds ([`old_harness::HOME_MARKERS`]).
///
/// Resolve the home and socket parent. Check the socket target too, but
/// keep the final name so bind and connect can refuse a symlink there.
///
/// # Errors
/// The [`HomeRefusal`] that names the rule broken.
pub fn check_home(
    home: &Path,
    socket: Option<&Path>,
    user_homes: &[PathBuf],
) -> Result<Bound, HomeRefusal> {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let home = resolved(&plain_absolute(home)?);
    if let Some((old, order)) = old_home_of(&home, user_homes) {
        return Err(match order {
            Equal => HomeRefusal::OldHome { home, old },
            Less => HomeRefusal::InsideOldHome { home, old },
            Greater => HomeRefusal::ContainsOldHome { home, old },
        });
    }
    // #9517: the rest of the old harness's property (its repository checkout,
    // its shared cargo target, its build volume) is no place for a seed home
    // either, and a seed home must not hold any of it.
    if let Some(owner) = old_harness::Property::for_user_homes(user_homes).overlaps(&home) {
        return Err(HomeRefusal::OldProperty { home, owner });
    }
    let socket = match socket {
        None => {
            // The default socket is checked where it leads: a `daemon.sock`
            // that is a symlink into an old home is the old daemon's socket.
            let socket = home.join(SOCKET_FILENAME);
            let leads_to = resolved(&socket);
            if leads_to != socket {
                let old = old_home_of(&leads_to, user_homes)
                    .map(|(old, _)| old)
                    .or_else(|| {
                        old_harness::Property::for_user_homes(user_homes).overlaps(&leads_to)
                    });
                if let Some(old) = old {
                    return Err(HomeRefusal::OldSocket {
                        socket: leads_to,
                        old,
                    });
                }
            }
            socket
        }
        Some(socket) => check_explicit_socket(socket, user_homes)?,
    };
    Ok(Bound { home, socket })
}

fn nonempty_os(name: &str) -> Option<OsString> {
    env_var_os(name).filter(|value| !value.is_empty())
}

/// Resolve and check the home and socket from an explicit path, the
/// environment and the default, in that order.
fn resolve(explicit: Option<&Path>) -> Result<Bound, HomeRefusal> {
    let home = match explicit {
        Some(path) => path.to_path_buf(),
        None => match nonempty_os(ENV_HOME) {
            Some(path) => PathBuf::from(path),
            None => default_home()?,
        },
    };
    let socket = nonempty_os(ENV_DAEMON_SOCKET_PATH)
        .or_else(|| nonempty_os(ENV_SOCKET))
        .map(PathBuf::from);
    check_home(&home, socket.as_deref(), &user_homes())
}

/// The home as the caller named it, before [`check_home`] followed its links:
/// `explicit`, else [`ENV_HOME`], else the default home.
#[must_use]
pub fn home_as_named(explicit: Option<&Path>, resolved: &Path) -> PathBuf {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| nonempty_os(ENV_HOME).map(PathBuf::from))
        .or_else(|| default_home().ok())
        .unwrap_or_else(|| resolved.to_path_buf())
}

/// `<user home>/.rsi-seed`. There is no fallback: without a user home and
/// without an override the seed has no place for its state and says so.
#[cfg(not(any(test, feature = "test-seam")))]
fn default_home() -> Result<PathBuf, HomeRefusal> {
    dirs::home_dir()
        .map(|home| home.join(HOME_DIR_NAME))
        .ok_or_else(|| {
            HomeRefusal::Unresolvable(format!(
                "no user home directory and no {ENV_HOME}; pass the home explicitly"
            ))
        })
}

/// A test build's default home is a private directory under the temporary
/// directory, never `<user home>/.rsi-seed`: a test that forgets to choose a
/// home must not write into the operator's.
#[cfg(any(test, feature = "test-seam"))]
#[allow(clippy::unnecessary_wraps)]
fn default_home() -> Result<PathBuf, HomeRefusal> {
    Ok(test_home())
}

#[cfg(any(test, feature = "test-seam"))]
fn test_home() -> PathBuf {
    std::env::temp_dir().join(format!("seed-test-home-{}", std::process::id()))
}

/// Bind this process to its home. A binary calls this first in `main`, with
/// the value of its home flag if it has one, before it opens anything.
///
/// The home is `explicit`, else [`ENV_HOME`], else `<user home>/.rsi-seed`; it
/// is checked by [`check_home`] and then fixed for the life of the process.
///
/// # Errors
/// The [`HomeRefusal`]; nothing was opened or created.
pub fn enter(explicit: Option<&Path>) -> Result<&'static Bound, HomeRefusal> {
    let wanted = resolve(explicit)?;
    let bound = BOUND.get_or_init(|| wanted.clone());
    if bound.home == wanted.home {
        Ok(bound)
    } else {
        Err(HomeRefusal::AlreadyBound {
            bound: bound.home.clone(),
            asked: wanted.home,
        })
    }
}

/// The home and socket of this process: what [`enter`] bound, else what the
/// environment and the default resolve to, checked the same way and then
/// fixed. A refusal ends the process with [`HOME_REFUSAL_EXIT_CODE`]: there is
/// no path on which a refused home is returned.
#[cfg(not(any(test, feature = "test-seam")))]
fn bound() -> Bound {
    BOUND
        .get_or_init(|| match resolve(None) {
            Ok(bound) => bound,
            Err(refusal) => refuse_start(refusal),
        })
        .clone()
}

/// Test builds: what [`enter`] bound, else the private test home. The test
/// home is not fixed, so one test process can move its temporary directory,
/// and it is not checked, because the temporary directory of a test run may
/// itself sit inside an old harness sandbox. [`ENV_HOME`] is not read here.
#[cfg(any(test, feature = "test-seam"))]
fn bound() -> Bound {
    if let Some(bound) = BOUND.get() {
        return bound.clone();
    }
    let home = test_home();
    let socket = nonempty_os(ENV_DAEMON_SOCKET_PATH)
        .or_else(|| nonempty_os(ENV_SOCKET))
        .map_or_else(|| home.join(SOCKET_FILENAME), PathBuf::from);
    Bound { home, socket }
}

/// The seed home: the one root of everything the seed reads or writes.
#[must_use]
pub fn home() -> PathBuf {
    bound().home
}

/// The seed home under its older name in this code base.
#[must_use]
pub fn data_dir() -> PathBuf {
    home()
}

/// A path inside the seed home. The second argument named a `/tmp` fallback
/// file for a process without a home directory; the seed has no such fallback
/// and ignores it.
#[must_use]
pub fn data_path(subpath: &str, _fallback_name: &str) -> PathBuf {
    home().join(subpath)
}

/// Where the default seed home of the user whose home is `user_home` lies.
/// It answers "is this the user's own seed home", never "where is my state":
/// that is [`home`].
#[must_use]
pub fn default_home_of(user_home: &Path) -> PathBuf {
    user_home.join(HOME_DIR_NAME)
}

/// The directory of installed binaries inside the seed home.
#[must_use]
pub fn install_dir() -> PathBuf {
    home().join(INSTALL_DIR_NAME)
}

/// The database path inside the seed home.
#[must_use]
pub fn database_path() -> PathBuf {
    home().join(DB_FILENAME)
}

/// The daemon socket: [`ENV_DAEMON_SOCKET_PATH`], else [`ENV_SOCKET`], else
/// `daemon.sock` inside the home. Checked with the home ([`check_home`]).
#[must_use]
pub fn default_socket_path() -> PathBuf {
    bound().socket
}

/// The daemon socket for a client; the same answer as [`default_socket_path`].
#[must_use]
pub fn resolve_socket_path() -> PathBuf {
    default_socket_path()
}

/// A helper binary beside the running executable, or `None`. Helpers are
/// never looked up on `PATH` or in another installation.
#[must_use]
pub fn sibling_helper(name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    Some(std::env::current_exe().ok()?.parent()?.join(file))
}

static ENV_READ: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static ENV_REFUSED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn note(set: &Mutex<BTreeSet<String>>, name: &OsStr) {
    if let Ok(mut names) = set.lock() {
        names.insert(name.to_string_lossy().into_owned());
    }
}

/// What [`env_var`] makes of a value that is a path of the old harness.
enum Foreign {
    /// Not a path of the old harness: hand the value out.
    No,
    /// A variable that is not the seed's (`CARGO_TARGET_DIR`, `TMPDIR`): the
    /// answer is "not set", as for a variable of the old harness.
    Unset,
}

/// Name endings of a seed variable that names a directory the seed keeps state
/// in (`SEED_SANDBOX_BASE`, `SEED_SPILL_DIR`, `SEED_TARGET_POOL_ROOT`). Such a
/// directory must not lie in the old harness's property and must not hold any
/// of it either.
pub const SEED_STATE_DIR_SUFFIXES: [&str; 3] = ["_DIR", "_ROOT", "_BASE"];

/// Name endings of every other seed variable whose value is a path or a list
/// of paths (`SEED_WORKSPACE_ROOTS`, `SEED_SQLITE_VEC_PATH`).
pub const SEED_PATH_SUFFIXES: [&str; 5] = ["_ROOTS", "_DIRS", "_PATH", "_FILE", "_DB"];

/// Seed variables whose value is a path although the name does not end like
/// one (a snapshot file, a guard program, a tool runner, the compiler cache).
/// A relative value in them is read from the working directory as well.
pub const SEED_PATH_NAMES: [&str; 5] = [
    "SEED_KNOWN_FAILURES_SNAPSHOT",
    "SEED_SCOPED_KNOWN_FAILURES",
    "SEED_SCOPED_TEST_CANDIDATE_GUARD",
    "SEED_LANDER_TOOL_RUNNER",
    "SEED_BUILD_SCCACHE",
];

/// Whether the value of the seed's own variable `name` reaches the old
/// harness's property (#9517).
///
/// The value is read as a list (`:` or `,` between entries). An absolute
/// entry is checked for every variable. A relative entry is checked, from
/// `cwd`, for a variable named like a path ([`SEED_STATE_DIR_SUFFIXES`],
/// [`SEED_PATH_SUFFIXES`]). A state directory is refused when it lies in the
/// property or holds some of it; any other path when it lies in it.
#[must_use]
pub fn seed_value_reaches_old_harness(
    name: &str,
    value: &OsStr,
    cwd: Option<&Path>,
    property: &old_harness::Property,
) -> bool {
    let state_dir = SEED_STATE_DIR_SUFFIXES
        .iter()
        .any(|suffix| name.ends_with(suffix));
    let path_named = state_dir
        || SEED_PATH_NAMES.contains(&name)
        || SEED_PATH_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix));
    let text = value.to_string_lossy();
    // The whole value is an entry too: a path may itself hold a `:` or a `,`.
    std::iter::once(text.as_ref())
        .chain(text.split([':', ',']))
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            let entry = Path::new(entry);
            let path = if entry.is_absolute() {
                entry.to_path_buf()
            } else if let (true, Some(cwd)) = (path_named, cwd) {
                cwd.join(entry)
            } else {
                return false;
            };
            if state_dir {
                property.overlaps(&path).is_some()
            } else {
                property.owner_of(&path).is_some()
            }
        })
}

/// #9517: no variable hands the seed a path inside the old harness's property.
///
/// One of the seed's own path overrides (`SEED_SANDBOX_BASE`,
/// `SEED_SPILL_DIR`, `SEED_TARGET_POOL_ROOT` and every other `SEED_*` name)
/// with such a value is a configuration that would put seed state into the
/// old installation: the process ends with [`HOME_REFUSAL_EXIT_CODE`], as it
/// does for a refused home ([`seed_value_reaches_old_harness`] says what
/// "such a value" is). The home and the socket variables are left to
/// [`check_home`], which refuses them with its own, more exact message. Any
/// other variable whose value is a path in the property reads as "not set".
fn foreign_value(key: &OsStr, value: &OsStr) -> Foreign {
    if value.is_empty() {
        return Foreign::No;
    }
    let name = key.to_string_lossy();
    // `PATH` is a list a binary has already cleaned ([`enter_process`]); the fence refuses the rest.
    if [ENV_HOME, ENV_SOCKET, ENV_DAEMON_SOCKET_PATH, "PATH"].contains(&name.as_ref()) {
        return Foreign::No;
    }
    if old_harness::is_seed_env_name(key) {
        let cwd = std::env::current_dir().ok();
        if !seed_value_reaches_old_harness(&name, value, cwd.as_deref(), old_harness_property()) {
            return Foreign::No;
        }
        refuse_start(format_args!(
            "{name} names a path inside the old harness's property; the seed keeps no state there"
        ));
    }
    if !old_harness_property().owns_env_value(value) {
        return Foreign::No;
    }
    note(&ENV_REFUSED, key);
    Foreign::Unset
}

/// `std::env::var` for the seed. The name is recorded ([`env_names_read`]), a
/// variable of the old harness is never read (the answer is "not set"), and no
/// value that is a path of the old harness is handed out (`foreign_value`).
///
/// # Errors
/// As `std::env::var`.
pub fn env_var<K: AsRef<OsStr>>(key: K) -> Result<String, std::env::VarError> {
    let key = key.as_ref();
    if old_harness::is_env_name(key) {
        note(&ENV_REFUSED, key);
        return Err(std::env::VarError::NotPresent);
    }
    note(&ENV_READ, key);
    let value = std::env::var(key)?;
    match foreign_value(key, OsStr::new(&value)) {
        Foreign::No => Ok(value),
        Foreign::Unset => Err(std::env::VarError::NotPresent),
    }
}

/// `std::env::var_os` for the seed; see [`env_var`].
pub fn env_var_os<K: AsRef<OsStr>>(key: K) -> Option<OsString> {
    let key = key.as_ref();
    if old_harness::is_env_name(key) {
        note(&ENV_REFUSED, key);
        return None;
    }
    note(&ENV_READ, key);
    let value = std::env::var_os(key)?;
    match foreign_value(key, &value) {
        Foreign::No => Some(value),
        Foreign::Unset => None,
    }
}

/// The names of every variable in this process's environment. No value is
/// read: a launcher uses the list to decide what to remove from a child's.
#[must_use]
pub fn env_names() -> Vec<OsString> {
    std::env::vars_os().map(|(name, _)| name).collect()
}

/// Every variable name this process asked [`env_var`] or [`env_var_os`] for.
#[must_use]
pub fn env_names_read() -> Vec<String> {
    ENV_READ
        .lock()
        .map(|names| names.iter().cloned().collect())
        .unwrap_or_default()
}

/// Every old-harness variable name the code asked for and was refused.
#[must_use]
pub fn env_names_refused() -> Vec<String> {
    ENV_REFUSED
        .lock()
        .map(|names| names.iter().cloned().collect())
        .unwrap_or_default()
}

/// A variable's value when it is set and not empty.
///
/// # Errors
/// `VarError::NotPresent` when it is unset or empty.
pub fn env_nonempty(name: &str) -> Result<String, std::env::VarError> {
    match env_var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(std::env::VarError::NotPresent),
    }
}

/// Derive the exact process-ownership namespace for the configured/default
/// daemon socket and its sibling database.
pub fn process_ownership_namespace() -> String {
    PROCESS_OWNERSHIP_NAMESPACE
        .get()
        .cloned()
        .unwrap_or_else(unbound_process_ownership_namespace)
}

#[cfg(not(any(test, feature = "test-seam")))]
fn unbound_process_ownership_namespace() -> String {
    process_ownership_namespace_for_socket(&default_socket_path())
}

// #1428: a test process that binds no daemon domain must not claim the host daemon's processes.
#[cfg(any(test, feature = "test-seam"))]
fn unbound_process_ownership_namespace() -> String {
    process_ownership_namespace_for_socket(&test_home().join(SOCKET_FILENAME))
}

/// Bind the process-wide ownership namespace to the daemon's resolved config
/// before any external command can spawn. Repeating the same initialization is
/// harmless; attempting to change daemon domains in one process fails closed.
pub fn initialize_process_ownership_namespace(socket_path: &Path) -> Result<(), String> {
    let expected = process_ownership_namespace_for_socket(socket_path);
    if let Some(current) = PROCESS_OWNERSHIP_NAMESPACE.get() {
        return if current == &expected {
            Ok(())
        } else {
            Err("process ownership namespace was already bound to another daemon domain".into())
        };
    }
    match PROCESS_OWNERSHIP_NAMESPACE.set(expected) {
        Ok(()) => Ok(()),
        Err(value) if PROCESS_OWNERSHIP_NAMESPACE.get() == Some(&value) => Ok(()),
        Err(_) => Err(
            "process ownership namespace initialization raced with another daemon domain".into(),
        ),
    }
}

/// Derive a stable, collision-free textual ownership namespace from the exact
/// socket/database domain bytes.
///
/// Hex encoding is deliberate: paths need not be UTF-8 on Unix, and a lossy
/// conversion could collapse two distinct daemon domains into one kill
/// authority. The versioned framing also keeps the socket and database fields
/// unambiguous if the representation ever evolves.
pub fn process_ownership_namespace_for_socket(socket_path: &Path) -> String {
    let database_path = socket_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(DB_FILENAME);
    format!(
        "{PROCESS_OWNER_TAG}:socket={}:database={}",
        encode_path_bytes(socket_path),
        encode_path_bytes(&database_path),
    )
}

#[cfg(unix)]
fn encode_path_bytes(path: &Path) -> String {
    encode_hex(path.as_os_str().as_bytes())
}

// The daemon itself targets Unix (Unix sockets and `/proc` fencing). Keeping a
// fallback makes rsi-common portable for tooling builds without pretending a
// lossy value is used by the Unix process-ownership fence.
#[cfg(not(unix))]
fn encode_path_bytes(path: &Path) -> String {
    encode_hex(path.to_string_lossy().as_bytes())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory that no old harness home contains. The temporary
    /// directory of a test run can sit inside an old harness sandbox, where
    /// every home would rightly be refused, so the scratch is made elsewhere.
    fn scratch() -> tempfile::TempDir {
        for base in ["/tmp", "/var/tmp", "/dev/shm"] {
            let Ok(dir) = tempfile::Builder::new()
                .prefix("seed-identity-")
                .tempdir_in(base)
            else {
                continue;
            };
            let root = dir.path().canonicalize().expect("canonical scratch");
            if old_home_of(&root, &[]).is_none() {
                return dir;
            }
        }
        panic!("no scratch directory outside an old harness home");
    }

    fn user_home(scratch: &tempfile::TempDir) -> PathBuf {
        let home = scratch
            .path()
            .canonicalize()
            .expect("canonical")
            .join("user");
        std::fs::create_dir_all(&home).expect("user home");
        home
    }

    #[test]
    fn a_fresh_home_is_accepted_and_owns_its_socket() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let home = user.join(HOME_DIR_NAME);
        let bound = check_home(&home, None, std::slice::from_ref(&user)).expect("accepted");
        assert_eq!(bound.home, home);
        assert_eq!(bound.socket, home.join(SOCKET_FILENAME));
    }

    #[cfg(unix)]
    #[test]
    fn operator_socket_resolves_parents_but_never_the_endpoint() {
        use crate::rpc::operator_socket_id;
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::os::unix::net::UnixListener;

        // Isolate both the relative working directory and the socket override.
        if std::env::var_os("SOCKET_TEST_CHILD").is_none() {
            let dir = scratch();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(dir.path())
                .env_clear()
                .env("SOCKET_TEST_CHILD", "1")
                .env(ENV_HOME, "link/home/")
                .env(ENV_DAEMON_SOCKET_PATH, "./link/home//daemon.sock")
                .args([
                    "--exact",
                    "identity::tests::operator_socket_resolves_parents_but_never_the_endpoint",
                ])
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        std::fs::create_dir("real").unwrap();
        std::fs::create_dir("real/home").unwrap();
        symlink("real", "link").unwrap();
        let home = Path::new("real/home").canonicalize().unwrap();
        let socket = home.join(SOCKET_FILENAME);
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let bound = resolve(None).unwrap();
        let id = operator_socket_id(&bound.home, &bound.socket).unwrap();
        assert_eq!(
            operator_socket_id(&home, Path::new("./link/home//daemon.sock")).unwrap(),
            id
        );

        std::fs::rename(&socket, home.join("direct")).unwrap();
        symlink("direct", &socket).unwrap();
        let bound = resolve(None).unwrap();
        assert!(operator_socket_id(&bound.home, &bound.socket).is_err());
        // The explicit pair is independent even of a bad ambient socket.
        assert_eq!(operator_socket_id(&home, &home.join("direct")).unwrap(), id);
    }

    #[test]
    fn the_default_home_beside_an_existing_old_home_is_accepted() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let old = user.join(old_harness::HOME_DIR_NAME);
        std::fs::create_dir_all(&old).expect("old home");
        std::fs::write(old.join("rsi.db"), b"").expect("marker");
        let home = user.join(HOME_DIR_NAME);
        assert!(check_home(&home, None, std::slice::from_ref(&user)).is_ok());
    }

    #[test]
    fn the_old_home_is_refused_by_name_even_when_it_does_not_exist() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let old = user.join(old_harness::HOME_DIR_NAME);
        assert_eq!(
            check_home(&old, None, std::slice::from_ref(&user)),
            Err(HomeRefusal::OldHome {
                home: old.clone(),
                old
            })
        );
    }

    #[test]
    fn a_home_inside_the_old_home_is_refused_by_name() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let old = user.join(old_harness::HOME_DIR_NAME);
        let home = old.join("sandboxes").join("seed");
        assert_eq!(
            check_home(&home, None, std::slice::from_ref(&user)),
            Err(HomeRefusal::InsideOldHome { home, old })
        );
    }

    #[test]
    fn a_home_that_contains_the_old_home_is_refused_by_name() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let old = user.join(old_harness::HOME_DIR_NAME);
        for home in [user.clone(), PathBuf::from("/")] {
            assert_eq!(
                check_home(&home, None, std::slice::from_ref(&user)),
                Err(HomeRefusal::ContainsOldHome {
                    home,
                    old: old.clone()
                })
            );
        }
    }

    #[test]
    fn an_old_home_under_another_name_is_recognised_by_each_marker() {
        for marker in old_harness::HOME_MARKERS {
            let scratch = scratch();
            let moved = scratch
                .path()
                .canonicalize()
                .expect("canonical")
                .join("moved");
            let file = moved.join(marker);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("dirs");
            std::fs::write(&file, b"").expect("marker");
            assert_eq!(
                check_home(&moved, None, &[]),
                Err(HomeRefusal::OldHome {
                    home: moved.clone(),
                    old: moved.clone()
                }),
                "marker {marker}"
            );
            let inside = moved.join("deeper").join("home");
            assert_eq!(
                check_home(&inside, None, &[]),
                Err(HomeRefusal::InsideOldHome {
                    home: inside,
                    old: moved.clone()
                }),
                "marker {marker}"
            );
            let above = scratch.path().canonicalize().expect("canonical");
            assert_eq!(
                check_home(&above, None, &[]),
                Err(HomeRefusal::ContainsOldHome {
                    home: above,
                    old: moved
                }),
                "marker {marker}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_the_old_home_is_refused() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let old = user.join(old_harness::HOME_DIR_NAME);
        std::fs::create_dir_all(&old).expect("old home");
        let link = user.join("innocent");
        std::os::unix::fs::symlink(&old, &link).expect("symlink");
        assert_eq!(
            check_home(&link, None, std::slice::from_ref(&user)),
            Err(HomeRefusal::OldHome {
                home: old.clone(),
                old: old.clone()
            })
        );
        assert_eq!(
            check_home(&link.join("new"), None, std::slice::from_ref(&user)),
            Err(HomeRefusal::InsideOldHome {
                home: old.join("new"),
                old
            })
        );
    }

    #[test]
    fn the_old_daemon_socket_is_refused_by_name_and_by_content() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let home = user.join(HOME_DIR_NAME);
        let old = user.join(old_harness::HOME_DIR_NAME);
        let socket = old.join(SOCKET_FILENAME);
        assert_eq!(
            check_home(&home, Some(&socket), std::slice::from_ref(&user)),
            Err(HomeRefusal::OldSocket {
                socket,
                old: old.clone()
            })
        );
        let moved = user.join("moved");
        std::fs::create_dir_all(&moved).expect("moved old home");
        std::fs::write(moved.join("rsi.db"), b"").expect("marker");
        let socket = moved.join("any-name.sock");
        assert_eq!(
            check_home(&home, Some(&socket), std::slice::from_ref(&user)),
            Err(HomeRefusal::OldSocket { socket, old: moved })
        );
        let own = user.join("elsewhere").join(SOCKET_FILENAME);
        assert_eq!(
            check_home(&home, Some(&own), std::slice::from_ref(&user))
                .expect("a socket outside any old home")
                .socket,
            own
        );
    }

    // #9615: check_home and check_socket must both reject endpoint symlinks into or out of
    // #9615: old-harness property while preserving a valid outside endpoint symlink unresolved.
    #[cfg(unix)]
    #[test]
    fn explicit_socket_checks_refuse_old_harness_symlinks_and_preserve_endpoint_link() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let homes = std::slice::from_ref(&user);
        let seed_home = user.join(HOME_DIR_NAME);
        let old = user.join(old_harness::HOME_DIR_NAME);
        let old_repo = user.join(old_harness::REPOSITORY_DIR_NAME);
        let outside = user.join("outside");
        let outside_alias = user.join("outside-alias");
        std::fs::create_dir_all(&old).expect("old home");
        std::fs::create_dir_all(&old_repo).expect("old repo");
        std::fs::create_dir_all(&outside).expect("outside dir");
        // #9615: marker lets check_socket identify the scratch old home without touching real HOME.
        std::fs::write(old.join("rsi.db"), b"").expect("old marker");
        std::os::unix::fs::symlink(&outside, &outside_alias).expect("outside parent link");

        let real_outside = outside.join("real.sock");
        let in_old_target = old.join(SOCKET_FILENAME);
        let in_repo_target = old_repo.join(SOCKET_FILENAME);

        // #9615: (a) symlink inside old-harness property pointing to a socket outside.
        let in_old_to_outside = old.join("to-outside.sock");
        std::os::unix::fs::symlink(&real_outside, &in_old_to_outside).expect("in-old link");
        let in_repo_to_outside = old_repo.join("to-outside.sock");
        std::os::unix::fs::symlink(&real_outside, &in_repo_to_outside).expect("in-repo link");
        assert_eq!(
            check_home(&seed_home, Some(&in_old_to_outside), homes),
            Err(HomeRefusal::OldSocket {
                socket: in_old_to_outside.clone(),
                old: old.clone(),
            })
        );
        assert_eq!(
            check_socket(&in_old_to_outside),
            Err(HomeRefusal::OldSocket {
                socket: in_old_to_outside,
                old: old.clone(),
            })
        );
        assert_eq!(
            check_home(&seed_home, Some(&in_repo_to_outside), homes),
            Err(HomeRefusal::OldSocket {
                socket: in_repo_to_outside,
                old: old_repo.clone(),
            })
        );

        // #9615: (b) symlink outside pointing to a socket inside old-harness property.
        let outside_to_old = outside.join("to-old.sock");
        std::os::unix::fs::symlink(&in_old_target, &outside_to_old).expect("to-old link");
        let outside_to_repo = outside.join("to-repo.sock");
        std::os::unix::fs::symlink(&in_repo_target, &outside_to_repo).expect("to-repo link");
        assert_eq!(
            check_home(&seed_home, Some(&outside_to_old), homes),
            Err(HomeRefusal::OldSocket {
                socket: in_old_target.clone(),
                old: old.clone(),
            })
        );
        assert_eq!(
            check_socket(&outside_to_old),
            Err(HomeRefusal::OldSocket {
                socket: in_old_target,
                old,
            })
        );
        assert_eq!(
            check_home(&seed_home, Some(&outside_to_repo), homes),
            Err(HomeRefusal::OldSocket {
                socket: in_repo_target,
                old: old_repo,
            })
        );

        // #9615: (c) valid symlink outside resolves parent symlinks while preserving endpoint link.
        let valid_endpoint_link = outside.join("endpoint.sock");
        std::os::unix::fs::symlink(&real_outside, &valid_endpoint_link).expect("endpoint link");
        let aliased_input = outside_alias.join("endpoint.sock");
        assert_eq!(
            check_home(&seed_home, Some(&aliased_input), homes)
                .expect("valid explicit socket in check_home")
                .socket,
            valid_endpoint_link
        );
        assert_eq!(
            check_socket(&aliased_input).expect("valid explicit socket in check_socket"),
            valid_endpoint_link
        );
    }

    #[test]
    fn a_path_that_steps_upward_is_refused() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let sneaky = user.join("x").join("..").join(old_harness::HOME_DIR_NAME);
        assert_eq!(
            check_home(&sneaky, None, std::slice::from_ref(&user)),
            Err(HomeRefusal::NotPlain(sneaky))
        );
    }

    #[test]
    fn a_variable_of_the_old_harness_is_never_read() {
        for name in [
            "RSI_SOCKET",
            "RSI_SESSION_TOKEN",
            "RSID_PROFILE",
            "MOTHERSHIP_SOCKET",
            "FLYWHEEL_SOCKET",
        ] {
            assert!(old_harness::is_env_name(OsStr::new(name)), "{name}");
            assert_eq!(env_var(name), Err(std::env::VarError::NotPresent));
            assert_eq!(env_var_os(name), None);
            assert!(env_names_refused().contains(&name.to_string()), "{name}");
            assert!(!env_names_read().contains(&name.to_string()), "{name}");
        }
        let _ = env_var(ENV_SESSION_ID);
        assert!(env_names_read().contains(&ENV_SESSION_ID.to_string()));
    }

    #[test]
    fn every_name_differs_from_the_old_harness() {
        assert_ne!(HOME_DIR_NAME, old_harness::HOME_DIR_NAME);
        assert!(!old_harness::HOME_MARKERS.contains(&DB_FILENAME));
        assert!(!old_harness::is_env_name(OsStr::new(ENV_PREFIX)));
        for name in [
            ENV_HOME,
            ENV_SOCKET,
            ENV_DAEMON_SOCKET_PATH,
            ENV_SESSION_ID,
            ENV_SESSION_TOKEN,
            ENV_MODEL_INVOCATION_ID,
            ENV_PROCESS_OWNERSHIP_NAMESPACE,
        ] {
            assert!(name.starts_with(ENV_PREFIX), "{name}");
            assert!(!old_harness::is_env_name(OsStr::new(name)), "{name}");
        }
        for name in [
            DAEMON_BINARY,
            CLI_BINARY,
            SLICE_PARENT,
            SLICE_WORKERS,
            SLICE_BUILD,
            WORKER_UNIT_PREFIX,
            JOB_UNIT_PREFIX,
            BRANCH_PREFIX,
            PROCESS_OWNER_TAG,
            HELPER_RPC,
            HELPER_AGENT_MCP,
            HELPER_TURN_SHIM,
            HELPER_BUILD_RUSTC,
            HELPER_REPO_GUARD,
        ] {
            assert!(name.starts_with("seed"), "{name}");
        }
        assert!(SLICE_WORKERS.starts_with("seed-") && SLICE_WORKERS.ends_with(".slice"));
        assert!(PRIVATE_REF_ROOT.starts_with("refs/seed"));
    }

    #[test]
    fn a_test_build_never_defaults_to_the_users_home() {
        assert!(TEST_SEAM_BUILD);
        let home = home();
        assert!(home.starts_with(std::env::temp_dir()), "{}", home.display());
        assert_eq!(data_dir(), home);
        assert_eq!(data_path("x", "ignored"), home.join("x"));
        assert_eq!(database_path(), home.join(DB_FILENAME));
    }

    #[test]
    fn process_ownership_namespace_is_stable_and_socket_scoped() {
        let first = process_ownership_namespace_for_socket(Path::new("/tmp/seed-a/daemon.sock"));
        let repeated = process_ownership_namespace_for_socket(Path::new("/tmp/seed-a/daemon.sock"));
        let other = process_ownership_namespace_for_socket(Path::new("/tmp/seed-b/daemon.sock"));

        assert_eq!(first, repeated);
        assert_ne!(first, other);
        assert!(first.starts_with("seed-process-owner-v1:socket="));
        assert!(first.contains(":database="));
    }

    #[cfg(unix)]
    #[test]
    fn process_ownership_namespace_preserves_non_utf8_path_identity() {
        use std::os::unix::ffi::OsStringExt;

        let first = PathBuf::from(std::ffi::OsString::from_vec(vec![
            b'/', b't', b'm', b'p', 0x80,
        ]));
        let other = PathBuf::from(std::ffi::OsString::from_vec(vec![
            b'/', b't', b'm', b'p', 0x81,
        ]));
        assert_ne!(
            process_ownership_namespace_for_socket(&first),
            process_ownership_namespace_for_socket(&other),
        );
    }

    // #8750: the custody layer branches on `SESSION_TEMP_IS_EXTERNAL`, so the flag and the path must never disagree.
    #[test]
    fn the_session_temp_root_is_outside_its_sandbox_exactly_when_the_flag_says_so() {
        let root = Path::new("/home/someone/state/sandboxes/0f9c4a0e-8f7b-4d61-a4f2-1c6d2ee0dcb1");
        let temp = session_temp_root(root);
        assert_eq!(
            temp != root.join(SESSION_TEMP_DIR_NAME),
            SESSION_TEMP_IS_EXTERNAL
        );
        assert_ne!(
            temp,
            session_temp_root(Path::new("/home/someone/state/sandboxes/other"))
        );
    }

    // ---- #9517: the old harness's property, as an explicit list ----

    fn os(text: &str) -> OsString {
        OsString::from(text)
    }

    #[test]
    fn the_list_names_the_home_the_checkout_the_shared_target_and_the_build_volume() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        for owned in [
            user.join(".rsi"),
            user.join(".rsi/rsi.db"),
            user.join(".rsi/sandboxes/aaaa/src/lib.rs"),
            user.join(".rsi/install/rsid"),
            user.join("rsi/crates/x"),
            user.join(".cargo/shared-target/debug/incremental/a"),
            PathBuf::from("/srv/rsi-build/build-targets/t"),
            user.join("work/../.rsi/vault"),
        ] {
            assert!(property.owner_of(&owned).is_some(), "{}", owned.display());
        }
        for free in [
            user.clone(),
            user.join(".rsi-seed"),
            user.join(".rsi-seed/sandboxes/bbbb"),
            user.join("rsi-seed/crates/x"),
            user.join(".cargo/registry"),
            PathBuf::from("/srv/rsi-build-2/x"),
            PathBuf::from("/srv"),
        ] {
            assert_eq!(property.owner_of(&free), None, "{}", free.display());
        }
        // What holds a root overlaps it: deleting or granting it reaches the root.
        assert!(property.overlaps(&user).is_some());
        assert!(property.overlaps(Path::new("/srv")).is_some());
        assert_eq!(property.overlaps(&user.join(".rsi-seed")), None);
    }

    #[test]
    fn a_moved_old_home_and_a_symlink_into_one_are_owned_too() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        let moved = user.join("elsewhere");
        std::fs::create_dir_all(moved.join("sandboxes/x")).expect("moved");
        std::fs::write(moved.join("rsi.db"), b"").expect("marker");
        assert_eq!(property.owner_of(&moved.join("sandboxes/x")), Some(moved));
        std::fs::create_dir_all(user.join(".rsi/sandboxes")).expect("old");
        std::os::unix::fs::symlink(user.join(".rsi/sandboxes"), user.join("link")).expect("link");
        assert!(property.owner_of(&user.join("link/aaaa")).is_some());
    }

    #[test]
    fn a_test_build_takes_only_the_roots_it_lives_in_off_the_list() {
        let scratch = scratch();
        let user = user_home(&scratch);
        std::fs::create_dir_all(user.join(".rsi/sandboxes/me/.rsi-tmp")).expect("sandbox");
        std::fs::write(user.join(".rsi/rsi.db"), b"").expect("marker");
        let lives_in = user.join(".rsi/sandboxes/me/.rsi-tmp");
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user))
            .without_what_holds(std::slice::from_ref(&lives_in));
        assert_eq!(property.owner_of(&lives_in.join("scratch")), None);
        assert!(property.owner_of(&user.join("rsi/crates")).is_some());
        assert!(property.owner_of(Path::new("/srv/rsi-build/x")).is_some());
    }

    #[test]
    fn the_seeds_own_prefix_is_one_the_entry_scrub_keeps() {
        assert!(old_harness::SEED_ENV_PREFIXES.contains(&ENV_PREFIX));
        for name in [
            ENV_HOME,
            ENV_SOCKET,
            ENV_DAEMON_SOCKET_PATH,
            ENV_SESSION_TOKEN,
        ] {
            assert!(old_harness::is_seed_env_name(OsStr::new(name)), "{name}");
            assert!(!old_harness::is_env_name(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn the_old_harness_owns_its_units_and_none_of_the_seeds() {
        for unit in [
            "rsid.service",
            "rsid",
            "rsi.slice",
            "rsi-workers.slice",
            "rsi-build.slice",
            "rsi-worker-1234.scope",
            "rsi-job-9.service",
            "rsi-lander-1.scope",
        ] {
            assert!(old_harness::owns_unit(unit), "{unit}");
        }
        for unit in [
            DAEMON_UNIT,
            SLICE_PARENT,
            SLICE_WORKERS,
            SLICE_BUILD,
            "seed-worker-1.scope",
            "seed-job-1.service",
            "seed-lander-1.scope",
            "rsync.service",
            "rsibling.service",
        ] {
            assert!(!old_harness::owns_unit(unit), "{unit}");
        }
        for prefix in [
            WORKER_UNIT_PREFIX,
            JOB_UNIT_PREFIX,
            LANDER_UNIT_PREFIX,
            UNIT_NAME_STEM,
        ] {
            assert!(!old_harness::owns_unit(prefix), "{prefix}");
        }
    }

    // #9517 blocker 2: what a binary sheds at entry, by name and by value.
    #[test]
    fn entering_sheds_old_names_and_every_value_that_points_into_the_old_property() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        let old = user.join(".rsi");
        let sandbox = old.join("sandboxes/aaaa");
        let var = |name: &str, value: String| (os(name), OsString::from(value));
        let old_prefix = old_harness::ENV_PREFIXES[0];
        let vars = vec![
            var(
                &format!("{old_prefix}SOCKET"),
                format!("{}/daemon.sock", old.display()),
            ),
            var(&format!("{old_prefix}SESSION_TOKEN"), "secret".into()),
            var(
                &format!("{old_prefix}DAEMON_SOCKET_PATH"),
                "/elsewhere/d.sock".into(),
            ),
            var("CARGO_TARGET_DIR", "/srv/rsi-build/build-targets/t".into()),
            var("TMPDIR", format!("{}/.rsi-tmp", sandbox.display())),
            var(
                "GIT_CEILING_DIRECTORIES",
                format!("/a:{}/.rsi-tmp", sandbox.display()),
            ),
            var(
                "RUSTC_WRAPPER",
                format!("{}/install/rsi-build-rustc", old.display()),
            ),
            var("SCCACHE_DIR", "/srv/rsi-build/agent-sccache".into()),
            var(
                "PATH",
                format!(
                    "/usr/bin:{}/install:{}/.local/bin",
                    old.display(),
                    user.display()
                ),
            ),
            var("HOME", user.display().to_string()),
            // The seed's own variables stay, so that the read refuses them (exit 78).
            var("SEED_HOME", old.display().to_string()),
            var("SEED_SANDBOX_BASE", format!("{}/sandboxes", old.display())),
            var("SEEDD_PROFILE", format!("{}/profile", old.display())),
            var("EDITOR", "nvim".into()),
        ];
        let (report, path) = old_harness::disinherit_plan(&vars, &property);
        assert_eq!(report.old_names.len(), 3, "{report:?}");
        assert_eq!(
            report.foreign_valued,
            [
                "CARGO_TARGET_DIR",
                "TMPDIR",
                "GIT_CEILING_DIRECTORIES",
                "RUSTC_WRAPPER",
                "SCCACHE_DIR"
            ]
            .map(os)
        );
        assert_eq!(report.path_entries_dropped, 1);
        assert_eq!(
            path,
            Some(OsString::from(format!(
                "/usr/bin:{}/.local/bin",
                user.display()
            )))
        );
        // From a clean login shell there is nothing to shed.
        let clean = vec![
            var("PATH", "/usr/bin:/bin".into()),
            var("HOME", user.display().to_string()),
        ];
        let (report, path) = old_harness::disinherit_plan(&clean, &property);
        assert_eq!(report, old_harness::Disinherited::default());
        assert_eq!(path, None);
    }

    #[test]
    fn a_home_in_other_property_of_the_old_harness_is_refused() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let homes = std::slice::from_ref(&user);
        for home in [
            user.join("rsi/seed-home"),
            user.join(".cargo/shared-target/seed"),
            PathBuf::from("/srv/rsi-build/seed"),
            user.join(".cargo"),
            PathBuf::from("/srv"),
        ] {
            assert!(
                matches!(
                    check_home(&home, None, homes),
                    Err(HomeRefusal::OldProperty { .. })
                ),
                "{}",
                home.display()
            );
        }
        // A socket override anywhere in it is the old harness's as well.
        let seed = user.join(".rsi-seed");
        assert!(matches!(
            check_home(&seed, Some(Path::new("/srv/rsi-build/d.sock")), homes),
            Err(HomeRefusal::OldSocket { .. })
        ));
    }

    #[test]
    fn a_default_socket_that_is_a_symlink_into_an_old_home_is_refused() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let old = user.join(".rsi");
        let seed = user.join(".rsi-seed");
        std::fs::create_dir_all(&old).expect("old");
        std::fs::create_dir_all(&seed).expect("seed");
        std::fs::write(old.join(SOCKET_FILENAME), b"").expect("old socket");
        std::os::unix::fs::symlink(old.join(SOCKET_FILENAME), seed.join(SOCKET_FILENAME))
            .expect("link");
        assert!(matches!(
            check_home(&seed, None, std::slice::from_ref(&user)),
            Err(HomeRefusal::OldSocket { .. })
        ));
    }

    // ---- #9517 follow-ups of the second review ----

    #[test]
    fn a_home_variable_in_the_old_property_is_reported_for_refusal_and_not_dropped() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        for foreign in [
            user.join(".rsi"),
            user.join(".rsi/sandboxes/aaaa"),
            user.join("rsi"),
        ] {
            let vars = vec![(os("HOME"), foreign.clone().into_os_string())];
            let (report, _) = old_harness::disinherit_plan(&vars, &property);
            assert_eq!(report.foreign_home, Some(foreign));
            assert!(report.foreign_valued.is_empty(), "{report:?}");
        }
        let vars = vec![(os("HOME"), user.clone().into_os_string())];
        assert_eq!(
            old_harness::disinherit_plan(&vars, &property)
                .0
                .foreign_home,
            None
        );
    }

    #[test]
    fn a_child_environment_built_from_scratch_sheds_what_entering_sheds() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        let old_prefix = old_harness::ENV_PREFIXES[0];
        let var = |name: &str, value: String| (os(name), OsString::from(value));
        let vars = vec![
            var(&format!("{old_prefix}SOCKET"), "/x/daemon.sock".into()),
            var(
                "TMPDIR",
                format!("{}/.rsi/sandboxes/a/.rsi-tmp", user.display()),
            ),
            var(
                "RUSTC_WRAPPER",
                format!("{}/.rsi/install/wrap", user.display()),
            ),
            var("PATH", format!("/usr/bin:{}/.rsi/install", user.display())),
            var("EDITOR", "nvim".into()),
            var("SEED_SESSION_ID", "s".into()),
        ];
        let child = old_harness::env_for_child_from(vars, &property);
        assert_eq!(
            child,
            vec![
                var("PATH", "/usr/bin".into()),
                var("EDITOR", "nvim".into()),
                var("SEED_SESSION_ID", "s".into()),
            ]
        );
    }

    #[test]
    fn a_dangling_symlink_is_followed_to_where_it_would_lead() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        std::fs::create_dir_all(user.join("work")).expect("work");
        // Nothing of the old home exists: the link dangles twice over.
        let link = user.join("work/link");
        std::os::unix::fs::symlink(user.join(".rsi/not-yet"), &link).expect("link");
        assert_eq!(old_harness::resolved(&link), user.join(".rsi/not-yet"));
        assert_eq!(
            old_harness::resolved(&link.join("below/it")),
            user.join(".rsi/not-yet/below/it")
        );
        assert!(property.owner_of(&link).is_some());
        assert!(property.owner_of(&link.join("below")).is_some());
        // A relative link, a link to a link, and `..` behind a link.
        std::os::unix::fs::symlink("../.rsi", user.join("work/relative")).expect("relative");
        std::os::unix::fs::symlink("relative", user.join("work/twice")).expect("twice");
        assert_eq!(
            old_harness::resolved(&user.join("work/twice/x")),
            user.join(".rsi/x")
        );
        assert_eq!(
            old_harness::resolved(&user.join("work/relative/../rsi-seed")),
            user.join("rsi-seed")
        );
        // A loop ends and names no old path.
        std::os::unix::fs::symlink("loop", user.join("work/loop")).expect("loop");
        assert_eq!(property.owner_of(&user.join("work/loop")), None);
        // What exists resolves as the kernel resolves it.
        std::fs::create_dir_all(user.join("real/dir")).expect("real");
        std::os::unix::fs::symlink(user.join("real"), user.join("work/to-real")).expect("to-real");
        assert_eq!(
            old_harness::resolved(&user.join("work/to-real/dir")),
            user.join("work/to-real/dir")
                .canonicalize()
                .expect("canonical")
        );
        // A seed home, and a default socket, that dangle into the old home are refused.
        let homes = std::slice::from_ref(&user);
        std::os::unix::fs::symlink(user.join(".rsi/seed"), user.join("seed-home")).expect("home");
        assert!(check_home(&user.join("seed-home"), None, homes).is_err());
        let seed = user.join(".rsi-seed");
        std::fs::create_dir_all(&seed).expect("seed");
        std::os::unix::fs::symlink(user.join(".rsi/daemon.sock"), seed.join(SOCKET_FILENAME))
            .expect("socket");
        assert!(matches!(
            check_home(&seed, None, homes),
            Err(HomeRefusal::OldSocket { .. })
        ));
    }

    #[test]
    fn a_default_socket_that_leads_into_other_old_property_is_refused() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let seed = user.join(".rsi-seed");
        std::fs::create_dir_all(&seed).expect("seed");
        std::os::unix::fs::symlink(
            user.join(".cargo/shared-target/d.sock"),
            seed.join(SOCKET_FILENAME),
        )
        .expect("socket");
        assert!(matches!(
            check_home(&seed, None, std::slice::from_ref(&user)),
            Err(HomeRefusal::OldSocket { .. })
        ));
    }

    #[test]
    fn a_seed_path_variable_reaches_the_old_harness_in_every_spelling() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        let reaches = |name: &str, value: String| {
            seed_value_reaches_old_harness(name, OsStr::new(&value), Some(&user), &property)
        };
        let old = user.join(".rsi");
        for (name, value) in [
            ("SEED_SPILL_DIR", format!("{}/spill", old.display())),
            // Relative, from the user's home.
            ("SEED_SPILL_DIR", ".rsi/spill".to_string()),
            ("SEED_SANDBOX_BASE", ".rsi/sandboxes".to_string()),
            ("SEED_MEMORY_DIR", "work/../.rsi/memory".to_string()),
            // A state directory that holds the old property.
            ("SEED_SANDBOX_BASE", user.display().to_string()),
            ("SEED_TARGET_POOL_ROOT", "/srv".to_string()),
            ("SEED_CLOUD_DIR", ".".to_string()),
            // Lists, with either separator.
            (
                "SEED_WORKSPACE_ROOTS",
                format!("/work,{}/sandboxes/a", old.display()),
            ),
            ("SEED_WORKSPACE_ROOTS", "/work, rsi".to_string()),
            ("SEED_SOME_DIRS", format!("/a:{}", old.display())),
            // An absolute path in a variable not named like one.
            ("SEED_ANYTHING", format!("{}/x", old.display())),
        ] {
            assert!(reaches(name, value.clone()), "{name}={value}");
        }
        for (name, value) in [
            (
                "SEED_SPILL_DIR",
                format!("{}/.rsi-seed/spill", user.display()),
            ),
            ("SEED_SPILL_DIR", ".rsi-seed/spill".to_string()),
            ("SEED_SANDBOX_BASE", "/data/seed/sandboxes".to_string()),
            // A list of roots may hold old property: a root is not a directory the seed owns.
            ("SEED_WORKSPACE_ROOTS", user.display().to_string()),
            // Not paths: a relative word in a variable not named like a path is not read as one.
            ("SEED_AGENT_PYTHON_POLICY", "rsi".to_string()),
            ("SEED_BUILD_MODEL", ".rsi".to_string()),
            ("SEED_QUEUE_ENABLED", "1".to_string()),
        ] {
            assert!(!reaches(name, value.clone()), "{name}={value}");
        }
    }

    #[test]
    fn a_binary_with_the_test_seam_runs_only_inside_a_test() {
        let none = |_: &str| false;
        assert!(test_seam_binary_may_run(false, none));
        assert!(!test_seam_binary_may_run(true, none));
        for marker in ["CARGO_MANIFEST_DIR", "NEXTEST", ENV_TEST_SEAM_BINARY] {
            assert!(
                test_seam_binary_may_run(true, |name| name == marker),
                "{marker}"
            );
        }
        assert!(!test_seam_binary_may_run(true, |name| name == "HOME"));
    }

    #[test]
    fn a_recursive_delete_refuses_the_old_harness_and_removes_the_seeds_own() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        let old = user.join(".rsi/sandboxes/aaaa/target");
        let own = user.join(".rsi-seed/worker-isolation-canary/abc");
        for dir in [&old, &own] {
            std::fs::create_dir_all(dir.join("inner")).expect("tree");
        }
        for refused in [old.clone(), user.join(".rsi"), user.clone()] {
            let error = remove_dir_all_beside(&refused, &property).expect_err("refused");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{error}"
            );
        }
        assert!(old.join("inner").is_dir());
        remove_dir_all_beside(&own, &property).expect("removed");
        assert!(!own.exists());
    }

    // ---- #9517 repair round: `..` behind a symlink ----

    /// `work/link -> <user>/.rsi/sandboxes`, with the old home really there.
    fn link_into_the_old_sandboxes(user: &Path) -> PathBuf {
        std::fs::create_dir_all(user.join(".rsi/sandboxes")).expect("old sandboxes");
        std::fs::write(user.join(".rsi/rsi.db"), b"db").expect("old database");
        std::fs::create_dir_all(user.join("work")).expect("work");
        let link = user.join("work/link");
        std::os::unix::fs::symlink(user.join(".rsi/sandboxes"), &link).expect("link");
        link
    }

    // Red at e45b13d9d0: `owner_of` and `overlaps` folded `..` before any link was followed, so
    // `work/link/..` was read as `work` and `work/link/../rsi.db` as `work/rsi.db`.
    #[test]
    fn dotdot_behind_a_symlink_is_read_as_the_kernel_reads_it() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        let link = link_into_the_old_sandboxes(&user);
        for path in [
            link.join(".."),
            link.join("../rsi.db"),
            link.join("../vault/key"),
        ] {
            assert_eq!(
                property.owner_of(&path),
                Some(user.join(".rsi")),
                "{}",
                path.display()
            );
            assert!(property.overlaps(&path).is_some(), "{}", path.display());
        }
        // The same through a relative link, and through a link whose target does not exist.
        std::os::unix::fs::symlink("../.rsi/sandboxes", user.join("work/relative")).expect("link");
        std::os::unix::fs::symlink(
            user.join(".cargo/shared-target/debug"),
            user.join("work/gone"),
        )
        .expect("link");
        assert!(
            property
                .owner_of(&user.join("work/relative/../rsi.db"))
                .is_some()
        );
        assert!(property.owner_of(&user.join("work/gone/../x")).is_some());
        // What holds a root, reached that way.
        std::fs::create_dir_all(user.join("deep/er")).expect("deep");
        std::os::unix::fs::symlink(user.join("deep/er"), user.join("work/up")).expect("link");
        assert_eq!(property.owner_of(&user.join("work/up/../..")), None);
        assert!(property.overlaps(&user.join("work/up/../..")).is_some());
        // The shell's reading is kept: a folded spelling inside the property is still owned.
        assert!(
            property
                .owner_of(&user.join("work/../.rsi/vault"))
                .is_some()
        );
        // And nothing is owned that no reading puts there.
        assert_eq!(property.owner_of(&user.join("work/up/../x")), None);
        assert_eq!(property.owner_of(&user.join("work/./plain/..")), None);
    }

    // Red at e45b13d9d0 for the same reason: each entry point asked the property about the
    // folded spelling only.
    #[test]
    fn dotdot_behind_a_symlink_is_refused_at_every_entry_point() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        let link = link_into_the_old_sandboxes(&user);
        // A recursive delete of `link/..` would have removed the old home.
        let error = remove_dir_all_beside(&link.join(".."), &property).expect_err("refused");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(user.join(".rsi/rsi.db").is_file());
        // A seed state directory, relative to `work`.
        let work = user.join("work");
        for value in ["link/../spill", "link/..", "./link/../x"] {
            assert!(
                seed_value_reaches_old_harness(
                    "SEED_SPILL_DIR",
                    OsStr::new(value),
                    Some(&work),
                    &property
                ),
                "{value}"
            );
        }
        // `HOME`.
        let vars = vec![(os("HOME"), link.join("..").into_os_string())];
        assert_eq!(
            old_harness::disinherit_plan(&vars, &property)
                .0
                .foreign_home,
            Some(link.join(".."))
        );
        // Any other variable, and a `PATH` entry.
        let vars = vec![
            (os("TMPDIR"), link.join("../tmp").into_os_string()),
            (
                os("PATH"),
                OsString::from(format!("/usr/bin:{}", link.join("../install").display())),
            ),
        ];
        let (report, path) = old_harness::disinherit_plan(&vars, &property);
        assert_eq!(report.foreign_valued, [os("TMPDIR")]);
        assert_eq!(path, Some(os("/usr/bin")));
    }

    // Red at e45b13d9d0: the five names end in none of the path suffixes, so a relative value
    // in them was not read from the working directory.
    #[test]
    fn a_path_variable_not_named_like_one_is_read_from_the_working_directory_too() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        for name in SEED_PATH_NAMES {
            assert!(
                seed_value_reaches_old_harness(
                    name,
                    OsStr::new(".rsi/install/tool"),
                    Some(&user),
                    &property
                ),
                "{name}"
            );
            assert!(
                !seed_value_reaches_old_harness(
                    name,
                    OsStr::new(".rsi-seed/install/tool"),
                    Some(&user),
                    &property
                ),
                "{name}"
            );
        }
    }

    // Red at e45b13d9d0: a `HOME` in the old property stayed in the child's environment.
    #[test]
    fn a_child_environment_built_from_scratch_gets_no_home_in_the_old_property() {
        let scratch = scratch();
        let user = user_home(&scratch);
        let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
        let foreign = vec![
            (os("HOME"), user.join(".rsi").into_os_string()),
            (os("EDITOR"), os("nvim")),
        ];
        assert_eq!(
            old_harness::env_for_child_from(foreign, &property),
            vec![(os("EDITOR"), os("nvim"))]
        );
        let own = vec![(os("HOME"), user.clone().into_os_string())];
        assert_eq!(old_harness::env_for_child_from(own.clone(), &property), own);
    }

    // #9517, round 2: the whole value of a seed variable is an entry, beside its `:` and `,`
    // pieces. Red at e45b13d9d0 (the rewrite that read only the pieces) and green since
    // 29cea835a2: a home whose name holds a separator is cut in two by the split, and neither
    // half lies in the property.
    #[test]
    fn a_seed_path_with_a_separator_inside_a_component_is_read_whole() {
        let scratch = scratch();
        let root = scratch.path().canonicalize().expect("canonical");
        let elsewhere = root.join("elsewhere");
        for odd in ["we,ird", "we:ird", "a:b,c"] {
            let user = root.join(odd);
            let property = old_harness::Property::for_user_homes(std::slice::from_ref(&user));
            for name in ["SEED_SPILL_DIR", "SEED_WORKSPACE_ROOTS", "SEED_ANYTHING"] {
                let inside = format!("{}/.rsi/spill", user.display());
                assert!(
                    seed_value_reaches_old_harness(
                        name,
                        OsStr::new(&inside),
                        Some(&elsewhere),
                        &property
                    ),
                    "{name}={inside}"
                );
                let beside = format!("{}/.rsi-seed/spill", user.display());
                assert!(
                    !seed_value_reaches_old_harness(
                        name,
                        OsStr::new(&beside),
                        Some(&elsewhere),
                        &property
                    ),
                    "{name}={beside}"
                );
            }
        }
    }
}
