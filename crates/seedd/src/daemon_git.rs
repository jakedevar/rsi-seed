//! #9525: the kernel confines every git process this daemon starts for a
//! sandbox.
//!
//! The daemon runs `git` itself, unfenced, on ground it does not control: the
//! operator's repository when it makes a sandbox, and the session's own
//! sandbox before every later turn, whose git internals and configuration a
//! fenced agent can shape between turns. Three reviews of #9521 each found a
//! repository shape that led one of those processes to write outside. A walk
//! of the repository cannot be complete; this module does not look at shapes.
//! It names what a git process may touch and the kernel refuses the rest.
//!
//! # The seam
//!
//! Two functions installed once at start-up into the kept sandbox code
//! (`rsid_store::sandbox::git_worktree`):
//!
//! - the hook, called by all three constructors of git commands there. It
//!   puts the Landlock domain on the command (`pre_exec`: the ruleset is
//!   installed in the child, between `fork` and `exec`, and the child then
//!   proves it by an open of `/` that must be denied; if either step fails
//!   the spawn fails);
//! - the scope, called where the kept code hardens a command that targets a
//!   sandbox. That hardening starts git processes of its own, built inside
//!   `rsid-core` where no hook reaches; the scope runs it on a thread that
//!   carries the same domain, so those children inherit it.
//!
//! Which domain: the one the caller is inside ([`scope`], [`sync_scope`]), a
//! task-local value, so it follows an async function across its awaits and
//! is set again on a blocking thread. A git command built outside any scope
//! gets a domain of its own that names neither a repository nor a sandbox
//! (`Domain::unscoped`: the scratch of the worker fence's canary, which the
//! kept launch path builds through the same constructors). Where no domain
//! can be built the command cannot start ([`refuse_std`]): once this module
//! is installed there is no unconfined git from those constructors (P6).
//!
//! # The grants, per phase
//!
//! Every phase: read beneath the system's program and library directories
//! ([`SYSTEM_TREES`]) and `/etc`, read of `/dev/urandom`, read and write of
//! `/dev/null`, and execute of the system git ELF and its PT_INTERP loader
//! alone. No grant on
//! git's exec directory, a shell, a general interpreter or the working tree.
//!
//! # The loader (#9533)
//!
//! Landlock does not mediate executable mmap. The loader could run any
//! readable ELF if invoked on it. A second layer, restrict_git_process,
//! denies Git's creation of helper processes (including direct, non-shell
//! helpers) before they can exec. It permits threads, not fork or vfork.
//! This also rules out transports and the subprocesses used by clone.
//! The original execve is necessary. This is not a general sandbox for
//! arbitrary native code: the trusted system git, loader and libraries
//! must not themselves load hostile code in-process. Use a clean environment
//! even for probes and identity, fixed builtins (no external subcommands or
//! aliases), no protocol, no lazy fetch, and never grant a configured PATH.
//! Git's own chmod and timestamp operations are not mediated by Landlock.
//!
//! A third function is installed into `rsid-core`: the provider launch asks
//! git in the sandbox whether a commit identity is configured
//! (`git_worker_identity::fallback`), outside the kept constructors and
//! after the turn's scope has ended. That question gets a domain of its own
//! ([`Domain::for_identity`]): it reads the one sandbox and the user's git
//! configuration files, and writes nothing.
//!
//! No rule for a repository names a path inside the seed home, or one the
//! home lies inside (`Rules::repository`): a launch directory outside the
//! home whose `.git` leads into another session's sandbox is refused, not
//! granted.
//!
//! - **The repository, read** ([`Domain::for_repository`]: the walk's own git
//!   before an allocation): read of the launch repository's real git
//!   directory and common directory (and its `.git` file, for a linked
//!   worktree or a submodule). No write but `/dev/null`.
//! - **Store preparation**: separate domains for init (one new directory
//!   and templates), packing (read donor objects and seed bare repository)
//!   and validation (read seed bare repository, write its pack directory).
//! - **Allocation** ([`Domain::for_allocation`]): the same read, no
//!   donor write. The sandbox owns its refs and reads its store. Read and every
//!   write beneath this session's sandbox root, which the daemon makes
//!   empty beforehand (a rule can only name a directory that exists); read
//!   of the empty template directory.
//! - **A later turn** ([`Domain::for_turn`]: the re-check, custody's proofs,
//!   the origin refresh): read of the repository as above, no write there;
//!   read its store, read and every write beneath the sandbox root.
//!
//! The repository's working tree is in no phase: the daemon's git reads the
//! git directory, never the operator's files. The seed home is in no phase
//! but for those store, sandbox and template rules: the database, the
//! configuration, the socket and other sessions' sandboxes are neither
//! readable nor writable.
//!
//! # The rights the ruleset handles, and why not `SessionFsPolicy`
//!
//! `SessionFsPolicy` has two kinds of grant, and its read grant carries
//! execute. A domain built from it would let a command configured in the
//! sandbox run a script from the sandbox, which P2 forbids. So the domain is
//! built by `LandlockFence::from_rules` (added to the kept fence crate for
//! this), where read, execute and write are separate per rule. It handles
//! read, execute and every write right, device `ioctl`, the lookup of a
//! pathname Unix socket (no rule: git reaches neither the daemon's socket
//! nor the user bus), TCP bind and connect (no rule), and scopes signals.
//! Reads are handled (P3): what the walk in `crate::repository` checks about
//! reading is now also refused by the kernel.
//!
//! What it costs: a repository whose objects, refs or alternates lie outside
//! its own git directory is refused at git with `Permission denied`, where
//! the base refused some of these by the walk and admitted others (an
//! alternate outside the repository). A host whose git is not beneath the
//! system directories cannot launch in a repository.
//!
//! P4: every path a rule names is real (canonical) and is asked of
//! `identity::check_not_old_harness` in [`Rules::add`], the one place rules
//! are made.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rsi_common::identity;
use rsid_leaf::worker_fs_isolation::landlock::{
    LandlockFence, PathRule, WriteRights, kernel_abi, refuse_std,
};
use rsid_store::sandbox::git_worktree;

#[path = "daemon_git/checkout_identity.rs"]
pub mod checkout_identity;
#[path = "daemon_git/store.rs"]
mod store;
pub use store::{STORES, prepare};

/// Read, never execute (the shared libraries, git's own data). `/bin`,
/// `/sbin`, `/lib` and `/lib64` are links into `/usr` on most hosts.
#[cfg(not(target_os = "macos"))]
const SYSTEM_TREES: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64"];
// #1613: macOS keeps git and its libraries in the selected developer directory, both root-owned trees the Seatbelt profile already reads.
#[cfg(target_os = "macos")]
const SYSTEM_TREES: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/Library/Developer/CommandLineTools",
    "/Applications/Xcode.app",
];

// #1613: /usr/bin/git on macOS is an xcrun trampoline that forks xcodebuild, which no domain allows; run the selected developer directory's git.
#[cfg(target_os = "macos")]
fn developer_git(git: PathBuf) -> PathBuf {
    if git != Path::new("/usr/bin/git") {
        return git;
    }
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
        .find(|candidate| is_regular_executable(candidate))
        .and_then(|candidate| std::fs::canonicalize(candidate).ok())
        .unwrap_or(git)
}

/// Only the real git and its ELF loader. If discovery fails no git can start.
static GIT_PROGRAMS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();

/// The seed home, real. No rule for a repository may name a path inside it,
/// or a path it lies inside (review da6d4b66,
/// `repo_rules_allow_seed_home_paths`).
static SEED_HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// The dynamic loader an ELF program asks for (`PT_INTERP`), read from the
/// file: 64-bit, little-endian. `None` for anything else (a static program
/// needs none).
fn elf_interpreter(program: &Path) -> Option<PathBuf> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::ffi::OsStrExt;
    let word = |bytes: &[u8]| u64::from_le_bytes(bytes.try_into().unwrap_or_default());
    let mut file = std::fs::File::open(program).ok()?;
    let mut header = [0u8; 64];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != b"\x7fELF" || header[4] != 2 || header[5] != 1 {
        return None;
    }
    let table = word(&header[0x20..0x28]);
    let entry_size = u64::from(u16::from_le_bytes([header[0x36], header[0x37]]));
    let entries = u64::from(u16::from_le_bytes([header[0x38], header[0x39]]));
    if entry_size < 56 || entries > 256 {
        return None;
    }
    for index in 0..entries {
        let mut entry = [0u8; 56];
        file.seek(SeekFrom::Start(table.checked_add(index * entry_size)?))
            .ok()?;
        file.read_exact(&mut entry).ok()?;
        if u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]) != 3 {
            continue;
        }
        let (at, length) = (word(&entry[8..16]), word(&entry[32..40]));
        if length == 0 || length > 4096 {
            return None;
        }
        let mut name = vec![0u8; usize::try_from(length).ok()?];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut name).ok()?;
        let end = name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name.len());
        return Some(PathBuf::from(std::ffi::OsStr::from_bytes(&name[..end])));
    }
    None
}

fn is_regular_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

fn real_system_trees() -> Vec<PathBuf> {
    SYSTEM_TREES
        .iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .collect()
}

/// Verify a path granted read+execute as part of git's own runtime lies
/// beneath [`SYSTEM_TREES`], avoids the old harness, and is disjoint from
/// `SEED_HOME` (review 007d3439 of #9525, `git_programs_unbounded_paths`).
fn check_system_program_path(what: &str, path: &Path, trees: &[PathBuf]) -> Result<(), String> {
    if !trees.iter().any(|tree| path.starts_with(tree)) {
        return Err(format!(
            "{what} {} lies outside the system program trees",
            path.display()
        ));
    }
    identity::check_not_old_harness(path).map_err(|foreign| format!("{what}: {foreign}"))?;
    let Some(home) = SEED_HOME.get() else {
        return Err(format!("{what}: the seed home is not set"));
    };
    if path.starts_with(home) || home.starts_with(path) {
        return Err(format!(
            "{what} {} overlaps the seed home {}",
            path.display(),
            home.display()
        ));
    }
    Ok(())
}

/// What a domain may execute on this host: the first `git` on the daemon's
/// `PATH` and its loader. These and the reported installation directory must
/// resolve beneath [`SYSTEM_TREES`] and stay disjoint from `SEED_HOME` and
/// the old harness. The one question (`git --exec-path`) is asked in `/`,
/// with an empty environment and a 5 s bound, inside a domain that can
/// execute only the program and its loader and read the system trees.
fn git_programs() -> Result<Vec<PathBuf>, String> {
    let trees = real_system_trees();
    if trees.is_empty() {
        return Err("no system program tree exists on this host".into());
    }
    let path = identity::env_var_os("PATH").ok_or("the daemon has no PATH")?;
    let git = std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        .map(|dir| dir.join("git"))
        .find(|candidate| is_regular_executable(candidate))
        .ok_or("no executable git on an absolute entry of the daemon's PATH")?;
    let git = std::fs::canonicalize(&git).map_err(|error| format!("{}: {error}", git.display()))?;
    #[cfg(target_os = "macos")]
    let git = developer_git(git);
    if !is_regular_executable(&git) {
        return Err(format!(
            "git {} is not a regular executable file",
            git.display()
        ));
    }
    check_system_program_path("git", &git, &trees)?;
    let mut programs = vec![git.clone()];
    if let Some(loader) = elf_interpreter(&git) {
        if !loader.is_absolute() {
            return Err(format!(
                "git's dynamic loader {} is not an absolute path",
                loader.display()
            ));
        }
        let real_loader = std::fs::canonicalize(&loader)
            .map_err(|error| format!("the loader {}: {error}", loader.display()))?;
        if !is_regular_executable(&real_loader) {
            return Err(format!(
                "the loader {} is not a regular executable file",
                real_loader.display()
            ));
        }
        check_system_program_path("git's dynamic loader", &real_loader, &trees)?;
        programs.push(real_loader);
    }
    let mut rules = Rules {
        rules: Vec::new(),
        required: Vec::new(),
        #[cfg(target_os = "macos")]
        cwd_literals: Vec::new(),
    };
    rules
        .system_with(&programs)
        .map_err(|error| error.to_string())?;
    let domain = rules
        .build("asking git for its exec path".into())
        .map_err(|error| error.to_string())?;
    let mut ask = domain.isolated_git(&git);
    ask.arg("--exec-path");
    let answer = git_worktree::capture_command_bounded_for(
        ask,
        "git --exec-path",
        std::time::Duration::from_secs(5),
    )
    .map_err(|error| error.to_string())?;
    let exec_path = PathBuf::from(String::from_utf8_lossy(&answer.stdout).trim());
    if !answer.status.success() || !exec_path.is_absolute() {
        return Err(format!(
            "`git --exec-path` answered {:?}: {}",
            answer.status.code(),
            String::from_utf8_lossy(&answer.stderr).trim()
        ));
    }
    let real_exec_path = std::fs::canonicalize(&exec_path)
        .map_err(|error| format!("git's exec path {}: {error}", exec_path.display()))?;
    if !real_exec_path.is_dir() {
        return Err(format!(
            "git's exec path {} is not a directory",
            real_exec_path.display()
        ));
    }
    check_system_program_path("git's exec path", &real_exec_path, &trees)?;
    // Validate the reported installation, but grant no helpers in it.
    Ok(programs)
}
/// Read only (the loader's cache, the user database, the time zone, and the
/// kernel's random device, which Ubuntu 24.04's git reads: #9672).
const SYSTEM_READ: &[&str] = &["/etc", "/dev/urandom"];

/// Why a domain could not be built. The launch or the turn is refused with
/// it; no git runs (P6).
#[derive(Debug)]
pub struct Unconfinable(pub String);

/// How the refusal of P4 begins: a path a rule would name belongs to the old
/// harness. Only [`Rules::push`] writes it.
const OLD_HARNESS_GRANT: &str =
    "a path the daemon's git would be granted belongs to the old harness";

impl Unconfinable {
    /// Whether the domain was refused by P4: the repository or the sandbox
    /// it would name is the old harness's property. The launch is then
    /// refused under the name that refusal already has.
    pub fn is_old_harness(&self) -> bool {
        self.0.starts_with(OLD_HARNESS_GRANT)
    }
}

impl std::error::Error for Unconfinable {}

impl std::fmt::Display for Unconfinable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One kernel domain: what the git processes of one phase of one session may
/// touch.
pub struct Domain {
    fence: LandlockFence,
    repository: Option<Repository>,
    store: Option<store::Binding>,
    // Set only by store preparation, never by a borrower.
    bare_cwd: Option<PathBuf>,
    /// For the log: the phase and what it was built for.
    what: String,
}

tokio::task_local! {
    static DOMAIN: Arc<Domain>;
}

/// Run `work` with every git it makes confined to `domain`, across awaits.
pub async fn scope<F: std::future::Future>(domain: Arc<Domain>, work: F) -> F::Output {
    DOMAIN.scope(domain, work).await
}

/// The same for synchronous work, and the way a blocking thread carries the
/// domain of the task that started it.
pub fn sync_scope<T>(domain: Arc<Domain>, work: impl FnOnce() -> T) -> T {
    DOMAIN.sync_scope(domain, work)
}

/// The rules of one domain. Every path passes [`Rules::add`].
struct Rules {
    rules: Vec<PathRule>,
    /// Paths a rule must find: the repository and the sandbox. A system
    /// directory may be absent on a host.
    required: Vec<PathBuf>,
    // #1625: canonical working/holder directories needing literal file-read-data for macOS getcwd(3).
    #[cfg(target_os = "macos")]
    cwd_literals: Vec<PathBuf>,
}

impl Rules {
    /// The system part, the same in every phase.
    fn system() -> Result<Self, Unconfinable> {
        let mut rules = Self {
            rules: Vec::new(),
            required: Vec::new(),
            #[cfg(target_os = "macos")]
            cwd_literals: Vec::new(),
        };
        rules.system_with(GIT_PROGRAMS.get().map_or(&[][..], Vec::as_slice))?;
        Ok(rules)
    }

    /// The system part with `programs` as the only things executable.
    fn system_with(&mut self, programs: &[PathBuf]) -> Result<(), Unconfinable> {
        for path in SYSTEM_TREES {
            self.add_system(Path::new(path), true, false, WriteRights::None)?;
        }
        for path in SYSTEM_READ {
            self.add_system(Path::new(path), true, false, WriteRights::None)?;
        }
        for path in programs {
            self.add_system(path, true, true, WriteRights::None)?;
        }
        // A file rule: it carries open for reading and for writing, no more.
        self.add_system(Path::new("/dev/null"), true, false, WriteRights::All)
    }

    /// P4: the one place a rule is made. The path is asked of the
    /// old-harness list before it can be granted.
    fn push(&mut self, rule: PathRule) -> Result<(), Unconfinable> {
        identity::check_not_old_harness(&rule.path)
            .map_err(|foreign| Unconfinable(format!("{OLD_HARNESS_GRANT}: {foreign}")))?;
        self.rules.push(rule);
        Ok(())
    }

    fn add_system(
        &mut self,
        path: &Path,
        read: bool,
        execute: bool,
        write: WriteRights,
    ) -> Result<(), Unconfinable> {
        self.push(PathRule {
            path: path.to_path_buf(),
            read,
            execute,
            write,
            system: true,
        })
    }

    /// A rule for a real path that must exist. Never executable.
    fn add(&mut self, path: &Path, write: WriteRights) -> Result<(), Unconfinable> {
        self.required.push(path.to_path_buf());
        self.push(PathRule {
            path: path.to_path_buf(),
            read: true,
            execute: false,
            write,
            system: false,
        })
    }

    fn repository(
        &mut self,
        repository: &Repository,
        common: WriteRights,
    ) -> Result<(), Unconfinable> {
        // P1, "not the rest of the seed home": a launch directory outside
        // the home can keep its repository inside it (a gitfile or a link
        // to another session's sandbox, or to the home itself). No rule is
        // made for such a path, nor for one the home lies inside.
        let home = SEED_HOME.get().ok_or_else(|| {
            Unconfinable("the daemon's git was not installed (no seed home is known)".into())
        })?;
        for path in repository
            .gitfile
            .iter()
            .chain([&repository.git_dir, &repository.common])
        {
            if path.starts_with(home) || home.starts_with(path) {
                return Err(Unconfinable(format!(
                    "the repository keeps {} inside the seed home {} (or around it); the daemon's git is given no part of the home but the session's own sandbox",
                    path.display(),
                    home.display()
                )));
            }
        }
        if let Some(gitfile) = &repository.gitfile {
            self.add(gitfile, WriteRights::None)?;
        }
        if repository.git_dir != repository.common {
            self.add(&repository.git_dir, WriteRights::None)?;
        }
        self.add(&repository.common, common)?;
        #[cfg(target_os = "macos")]
        {
            // #1625: grant literal file-read-data (never subpath) on holder and start dirs so macOS git getcwd(3) succeeds without exposing working-tree files.
            self.add_cwd_literal(&repository.holder, home)?;
            self.add_cwd_literal(&repository.start, home)?;
        }
        Ok(())
    }

    // #1625: P1/P4-checked literal directory entry for macOS Seatbelt getcwd(3).
    #[cfg(target_os = "macos")]
    fn add_cwd_literal(&mut self, path: &Path, home: &Path) -> Result<(), Unconfinable> {
        if path.starts_with(home) || home.starts_with(path) {
            return Err(Unconfinable(format!(
                "the repository directory {} overlaps the seed home {}",
                path.display(),
                home.display()
            )));
        }
        identity::check_not_old_harness(path)
            .map_err(|foreign| Unconfinable(format!("{OLD_HARNESS_GRANT}: {foreign}")))?;
        if !self.cwd_literals.iter().any(|existing| existing == path) {
            self.required.push(path.to_path_buf());
            self.cwd_literals.push(path.to_path_buf());
        }
        Ok(())
    }

    fn build(self, what: String) -> Result<Arc<Domain>, Unconfinable> {
        #[cfg(target_os = "macos")]
        let fence = LandlockFence::from_rules_with_cwd_literals(&self.rules, &self.cwd_literals)
            .map_err(|error| Unconfinable(format!("{what}: {error}")))?;
        #[cfg(not(target_os = "macos"))]
        let fence = LandlockFence::from_rules(&self.rules)
            .map_err(|error| Unconfinable(format!("{what}: {error}")))?;
        if let Some(absent) = fence
            .missing()
            .iter()
            .find(|path| self.required.contains(path))
        {
            return Err(Unconfinable(format!(
                "{what}: {} does not exist, so no rule can name it",
                absent.display()
            )));
        }
        Ok(Arc::new(Domain {
            fence,
            what,
            repository: None,
            store: None,
            bare_cwd: None,
        }))
    }
}

/// A small regular file of git (a gitfile, `commondir`), never through a
/// link and never more than 64 KiB (review da6d4b66,
/// `repository_of_unbounded_async_read`): a FIFO, a device or a huge file in
/// its place is an error, not a read that never ends. Opened without
/// blocking and looked at again once open, so a swap between the two looks
/// changes nothing.
fn small_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    const CAP: u64 = 64 * 1024;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > CAP {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file of at most 64 KiB",
        ));
    }
    let mut text = String::new();
    file.take(CAP).read_to_string(&mut text)?;
    Ok(text)
}

/// What of a launch repository the daemon's git is given: real paths only.
/// This is not a judgement of the repository's shape. Whatever else git
/// would follow from there (an alternate, a linked `refs` or `objects`, a
/// work tree set elsewhere, an include) has no rule, and the kernel refuses
/// it.
struct Repository {
    /// `<top>/.git` when it is a file (a linked worktree, a submodule).
    gitfile: Option<PathBuf>,
    git_dir: PathBuf,
    common: PathBuf,
    // #1625: canonical working-tree root and starting directory for macOS getcwd(3) literal rules.
    holder: PathBuf,
    #[cfg(target_os = "macos")]
    start: PathBuf,
}

impl Repository {
    /// The repository `dir` lies in: the first directory, from `dir`
    /// upwards, that holds a `.git` entry. `None` when there is none.
    fn of(dir: &Path) -> Result<Option<Self>, Unconfinable> {
        let unreadable = |path: &Path, error: std::io::Error| {
            Unconfinable(format!(
                "the repository of {} cannot be named for the daemon's git: {}: {error}",
                dir.display(),
                path.display()
            ))
        };
        let start = std::fs::canonicalize(dir).map_err(|error| unreadable(dir, error))?;
        let mut holder = None;
        for candidate in start.ancestors() {
            match std::fs::symlink_metadata(candidate.join(".git")) {
                Ok(_) => {
                    holder = Some(candidate);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(unreadable(&candidate.join(".git"), error)),
            }
        }
        let Some(holder) = holder else {
            return Ok(None);
        };
        let entry = holder.join(".git");
        let real = std::fs::canonicalize(&entry).map_err(|error| unreadable(&entry, error))?;
        let (gitfile, git_dir) = if real.is_dir() {
            (None, real)
        } else {
            let text = small_file(&real).map_err(|error| unreadable(&real, error))?;
            let Some(pointer) = text.trim_end_matches(['\r', '\n']).strip_prefix("gitdir: ") else {
                return Err(Unconfinable(format!(
                    "{} is neither a git directory nor a `gitdir:` file",
                    entry.display()
                )));
            };
            // As git reads it: relative to the directory that holds `.git`.
            let named = holder.join(pointer);
            let git_dir =
                std::fs::canonicalize(&named).map_err(|error| unreadable(&named, error))?;
            (Some(real), git_dir)
        };
        let common = match small_file(&git_dir.join("commondir")) {
            Ok(text) => {
                let named = git_dir.join(text.trim_end_matches(['\r', '\n']));
                std::fs::canonicalize(&named).map_err(|error| unreadable(&named, error))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => git_dir.clone(),
            Err(error) => return Err(unreadable(&git_dir.join("commondir"), error)),
        };
        Ok(Some(Self {
            gitfile,
            git_dir,
            common,
            holder: holder.to_path_buf(),
            #[cfg(target_os = "macos")]
            start,
        }))
    }
}

/// A sandbox root as a rule may name it: real, and a directory.
fn real_sandbox(root: &Path) -> Result<PathBuf, Unconfinable> {
    let real = std::fs::canonicalize(root).map_err(|error| {
        Unconfinable(format!(
            "the sandbox root {} cannot be named for the daemon's git: {error}",
            root.display()
        ))
    })?;
    if real != root || !real.is_dir() {
        return Err(Unconfinable(format!(
            "the sandbox root {} is not a real directory (it resolves to {})",
            root.display(),
            real.display()
        )));
    }
    Ok(real)
}

/// Inspect the file as data. In particular a later turn's writable domain
/// and the checkout's own configuration must never apply to this command.
pub(super) fn list_config(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    require()?;
    let git = GIT_PROGRAMS
        .get()
        .and_then(|p| p.first())
        .ok_or("no confined git")?;
    let mut rules = Rules::system()?;
    rules.add(path, WriteRights::None)?;
    let domain = rules.build(format!("reading {}", path.display()))?;
    let mut command = domain.isolated_git(git);
    command
        .env("GIT_DIR", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["config", "--file"])
        .arg(path)
        .args(["--no-includes", "--null", "--list"]);
    let output = sync_scope(domain, || {
        git_worktree::capture_config_listing(command, "list repository config")
    })?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr)
            .trim_end()
            .to_string()
            .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

impl Domain {
    /// A fixed builtin that needs neither a checkout nor the daemon environment.
    fn isolated_git(&self, git: &Path) -> Command {
        #[cfg(target_os = "macos")]
        let mut command = self.fence.command_then(git, denied_in_child());
        #[cfg(not(target_os = "macos"))]
        let mut command = {
            let mut command = Command::new(git);
            self.fence.confine_std_then(&mut command, denied_in_child());
            command
        };
        command
            .current_dir("/")
            .env_clear()
            .stdin(std::process::Stdio::null());
        command
    }

    /// The walk's own git, before anything is made: the repository `dir`
    /// lies in is readable, nothing is writable. With no repository above
    /// `dir`, the system directories alone.
    pub fn for_repository(dir: &Path) -> Result<Arc<Self>, Unconfinable> {
        let mut rules = Rules::system()?;
        let repository = Repository::of(dir)?;
        if let Some(repository) = &repository {
            rules.repository(repository, WriteRights::None)?;
        }
        let mut domain = rules.build(format!("reading the repository of {}", dir.display()))?;
        Arc::get_mut(&mut domain).expect("new domain").repository = repository;
        Ok(domain)
    }

    /// The canonical paths already approved for this read domain. Reuse them
    /// to locate the config before Git can load it through repository setup.
    pub(super) fn repository_dirs(holder: &Path) -> Option<(PathBuf, PathBuf)> {
        DOMAIN
            .try_with(|domain| {
                let repo = domain.repository.as_ref()?;
                (repo.holder == holder).then(|| (repo.git_dir.clone(), repo.common.clone()))
            })
            .ok()
            .flatten()
    }

    /// The allocation of the sandbox `root` (made by the caller, empty) from
    /// the repository at `origin`.
    pub fn for_allocation(origin: &Path, root: &Path) -> Result<Arc<Self>, Unconfinable> {
        let mut rules = Rules::system()?;
        let Some(repository) = Repository::of(origin)? else {
            return Err(Unconfinable(format!(
                "{} is in no git repository",
                origin.display()
            )));
        };
        rules.repository(&repository, WriteRights::None)?;
        rules.add(&real_sandbox(root)?, WriteRights::All)?;
        if let Some(templates) = TEMPLATES.get() {
            rules.add(templates, WriteRights::None)?;
        }
        store::borrow(
            rules,
            &repository,
            root,
            format!("allocating {} from {}", root.display(), origin.display()),
        )
    }

    /// A later turn of the session whose sandbox is `root` and whose launch
    /// repository is at `origin` (both from the session's row, never from
    /// the sandbox's own files).
    pub fn for_turn(origin: &Path, root: &Path) -> Result<Arc<Self>, Unconfinable> {
        let mut rules = Rules::system()?;
        let Some(repository) = Repository::of(origin)? else {
            return Err(Unconfinable(format!(
                "{} is in no git repository any more",
                origin.display()
            )));
        };
        rules.repository(&repository, WriteRights::None)?;
        rules.add(&real_sandbox(root)?, WriteRights::All)?;
        // A self-contained #9533 snapshot needs no store even if a newer
        // launch created one. Absence can only narrow this domain. Custody
        // still checks the exact source and alternate before worker binding.
        if matches!(std::fs::symlink_metadata(root.join(".git/objects/info/alternates")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return rules.build(format!("a self-contained turn in {}", root.display()));
        }
        store::borrow(
            rules,
            &repository,
            root,
            format!(
                "a turn in {} (repository {})",
                root.display(),
                origin.display()
            ),
        )
    }

    /// The one question the kept provider launch asks of git in a sandbox
    /// before every turn (`rsid_core::git_worker_identity::fallback`: is a
    /// commit identity configured, `git config --get`), with the worker's
    /// environment and outside the worker fence. The sandbox is ground its
    /// agent shaped, so that git reads this one sandbox and the user's own
    /// git configuration files as its environment names them, writes
    /// nothing but `/dev/null`, and executes nothing but the system's
    /// programs. The sandbox is the directory directly below the daemon's
    /// sandbox base on the command's real path, never one the sandbox's own
    /// files name.
    fn for_identity(command: &Command) -> Result<Arc<Self>, Unconfinable> {
        let mut rules = Rules::system()?;
        let (Some(cwd), Some(base)) = (command.get_current_dir(), SANDBOX_BASE.get()) else {
            return Err(Unconfinable(
                "the worker identity question names no directory, or the sandbox base is not set"
                    .into(),
            ));
        };
        let outside = || {
            Unconfinable(format!(
                "the worker identity question is asked in {}, which is in no sandbox of this daemon",
                cwd.display()
            ))
        };
        let real = std::fs::canonicalize(cwd).map_err(|_| outside())?;
        let Some(std::path::Component::Normal(name)) = real
            .strip_prefix(base)
            .map_err(|_| outside())?
            .components()
            .next()
        else {
            return Err(outside());
        };
        rules.add(&real_sandbox(&base.join(name))?, WriteRights::None)?;
        // The user's configuration is half of the question. A file that is
        // absent, in the old harness (P4), or in the seed home (fail-closed)
        // is not granted; git then finds no identity in it.
        for file in user_configuration(command, &cwd) {
            if let Ok(real) = std::fs::canonicalize(&file)
                && real.is_file()
                && identity::check_not_old_harness(&real).is_ok()
                && SEED_HOME
                    .get()
                    .is_some_and(|home| !real.starts_with(home) && !home.starts_with(&real))
            {
                rules.add(&real, WriteRights::None)?;
            }
        }
        rules.build(format!("the worker identity question in {}", cwd.display()))
    }

    /// The only intended unscoped calls set up and verify the canary.
    fn unscoped() -> Result<Arc<Self>, Unconfinable> {
        let mut rules = Rules::system()?;
        let (Some(canary), Some(templates)) = (CANARY.get(), TEMPLATES.get()) else {
            return Err(Unconfinable("the daemon's git was not installed".into()));
        };
        rules.add(canary, WriteRights::All)?;
        rules.add(templates, WriteRights::None)?;
        rules.build("outside any scope (the worker fence canary's scratch)".into())
    }
}

/// The user's git configuration files as git would look for them with the
/// environment of `command` (which the caller cleared and set whole):
/// `GIT_CONFIG_GLOBAL` alone when it is set, else `$XDG_CONFIG_HOME/git/config`
/// (or `$HOME/.config/git/config`) and `$HOME/.gitconfig`. Relative values
/// are resolved against the command's `cwd` (not the daemon's own cwd).
fn user_configuration(command: &Command, cwd: &Path) -> Vec<PathBuf> {
    let set = |name: &str| {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value)
            .filter(|value| !value.is_empty())
            .map(|value| {
                let path = PathBuf::from(value);
                if path.is_absolute() {
                    path
                } else {
                    cwd.join(path)
                }
            })
    };
    if let Some(global) = set("GIT_CONFIG_GLOBAL") {
        return vec![global];
    }
    let home = set("HOME");
    let mut files = Vec::new();
    if let Some(xdg) = set("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config"))) {
        files.push(xdg.join("git/config"));
    }
    if let Some(home) = home {
        files.push(home.join(".gitconfig"));
    }
    files
}

/// The directory this daemon keeps its sandboxes in, real, set once it has
/// been checked (`Sandboxes::start`).
static SANDBOX_BASE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Tell this module where the sandboxes are. The first call wins.
pub fn sandboxes_are_under(base: &Path) {
    let _ = SANDBOX_BASE.set(base.to_path_buf());
}

/// The scratch of the kept worker fence's canary, in the seed home
/// (`rsid_providers::worker_isolation::run_probe_inner`).
const CANARY_SCRATCH: &str = "worker-isolation-canary";
static CANARY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// An empty directory in the seed home: the daemon's git takes its templates
/// from it and finds no user configuration in it (`XDG_CONFIG_HOME`).
static TEMPLATES: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
/// Commands the hook put a session's domain on, commands built outside any
/// scope (they got the canary scratch and nothing else), and commands it
/// left unable to start because no domain could be built.
static CONFINED: AtomicU64 = AtomicU64::new(0);
static UNSCOPED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
/// Worker identity questions that ran in their own domain.
static IDENTITY: AtomicU64 = AtomicU64::new(0);
/// Set once the start-up proof saw the kernel deny a confined git.
static PROVEN: AtomicBool = AtomicBool::new(false);

/// Capture the daemon PID before fork. In the child verify both parentage
/// and the kernel's denial of / before installing the child-process filter.
fn denied_in_child() -> impl FnMut() -> std::io::Result<()> {
    let parent = nix::unistd::getpid();
    move || check_parent_and_fence(parent)
}

fn check_parent_and_fence(parent: nix::unistd::Pid) -> std::io::Result<()> {
    // A killed daemon must not leave a writer running after the directory
    // lock has been released. This also applies to the read side of the pipe.
    #[cfg(target_os = "linux")]
    nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL)
        .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
    // Parent death before prctl would otherwise leave a live orphan. After
    // prctl the kernel owns this check, including while we enter exec.
    if nix::unistd::getppid() != parent {
        return Err(std::io::Error::from_raw_os_error(nix::libc::ECHILD));
    }
    #[cfg(target_os = "linux")]
    {
        match std::fs::File::open("/") {
            Err(error) if error.raw_os_error() == Some(nix::libc::EACCES) => {
                rsid_leaf::worker_fs_isolation::landlock::restrict_git_process()
            }
            _ => Err(std::io::Error::from_raw_os_error(
                nix::libc::ENOTRECOVERABLE,
            )),
        }
    }
    // #1618: Seatbelt applies inside sandbox-exec after pre_exec, so keep only the parent check here and prove fork denial post-apply.
    #[cfg(target_os = "macos")]
    {
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        rsid_leaf::worker_fs_isolation::landlock::restrict_git_process()
    }
}

/// The domain of the caller's scope, else the unscoped one, else none.
fn current() -> Option<(Arc<Domain>, bool)> {
    if let Ok(domain) = DOMAIN.try_with(Arc::clone) {
        return Some((domain, true));
    }
    match Domain::unscoped() {
        Ok(domain) => Some((domain, false)),
        Err(error) => {
            tracing::error!(%error, "no domain for a git command built outside any scope");
            None
        }
    }
}

/// The launch repository of each sandbox a turn was opened in, by sandbox
/// root: both from the session's row, written by [`turn_opened`]. Paths
/// only; the domain is built anew when it is needed.
static TURNS: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, PathBuf>>> =
    std::sync::Mutex::new(None);

/// A turn of the session whose sandbox is `root` and whose launch repository
/// is at `origin` was opened (`Sandboxes::open`).
pub fn turn_opened(root: &Path, origin: &Path) {
    TURNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_default()
        .insert(root.to_path_buf(), origin.to_path_buf());
}

/// The sandbox scope (review da6d4b66, `origin_refresh_unscoped_regression`):
/// work on one sandbox that the kept provider launch starts after the turn's
/// scope has ended (it moves the sandbox's `origin/rolling` forward from the
/// launch repository's). It runs in the domain of that sandbox's turn: the
/// sandbox, and its launch repository for reading. Only a registered
/// session supplies a source. Never accept the worker's marker as a path.
fn sandbox_scope(root: &Path, work: &mut dyn FnMut(Option<&Path>)) {
    let origin = TURNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|turns| turns.get(root).cloned());
    match origin.as_ref().map(|origin| Domain::for_turn(origin, root)) {
        Some(Ok(domain)) => DOMAIN.sync_scope(domain, || work(origin.as_deref())),
        Some(Err(error)) => {
            // Review 007d3439 of #9525 (`sandbox_scope_err_runs_unscoped`):
            // do NOT call `work()` here — running it without a scope would
            // fall through to `Domain::unscoped()` (canary only) and
            // increment UNSCOPED before failing. Returning without invoking
            // `work()` makes `in_daemon_git_sandbox_scope` return `None` so
            // `refresh_origin_rolling` returns `Ok(None)` cleanly.
            tracing::warn!(root = %root.display(), %error, "no domain for work on a sandbox; skipping sandbox-scoped git");
        }
        None => {}
    }
}

/// Never pass through loader variables, arbitrary Git settings, shell startup
/// files, an inherited PATH or provider credentials. A probe already carries
/// the operation's repository selection and hardening options. The identity
/// question alone keeps the paths needed to locate the user's gitconfig.
fn clean_environment(command: &mut Command, identity: bool) {
    let keep: Vec<_> = command
        .get_envs()
        .filter_map(|(key, value)| {
            let name = key.to_str()?;
            let allowed = if identity {
                matches!(name, "HOME" | "XDG_CONFIG_HOME" | "GIT_CONFIG_GLOBAL")
            } else {
                matches!(
                    name,
                    "GIT_DIR"
                        | "GIT_COMMON_DIR"
                        | "GIT_WORK_TREE"
                        | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                        | "GIT_NO_REPLACE_OBJECTS"
                        | "GIT_GRAFT_FILE"
                        | "GIT_CONFIG_COUNT"
                        | "GIT_OPTIONAL_LOCKS"
                ) || name.starts_with("GIT_CONFIG_KEY_")
                    || name.starts_with("GIT_CONFIG_VALUE_")
            };
            allowed.then_some((key.to_owned(), value?.to_owned()))
        })
        .collect();
    let path = GIT_PROGRAMS
        .get()
        .and_then(|p| p.first())
        .and_then(|git| git.parent());
    let Some(path) = path else {
        refuse_std(command);
        return;
    };
    command
        .env_clear()
        .envs(keep)
        .env("PATH", path)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_SSH_COMMAND", "false");
    rsid_core::sandbox_git::harden_command(command);
}

#[cfg(target_os = "macos")]
fn copy_git_context(source: &Command, destination: &mut Command) {
    // #1616: daemon git always starts from a cleared environment, even when no explicit values remain.
    destination.env_clear().envs(
        source
            .get_envs()
            .filter_map(|(key, value)| Some((key, value?))),
    );
    if let Some(dir) = source.get_current_dir() {
        destination.current_dir(dir);
    }
}

#[cfg(target_os = "macos")]
fn git_child(domain: &Domain, command: &mut Command) {
    let Some(git) = GIT_PROGRAMS.get().and_then(|programs| programs.first()) else {
        refuse_std(command);
        return;
    };
    if Path::new(command.get_program()).file_name() != Some(std::ffi::OsStr::new("git")) {
        refuse_std(command);
        return;
    }
    let mut child = domain.fence.command_then(git, denied_in_child());
    child
        .args(command.get_args())
        .stdin(std::process::Stdio::null());
    copy_git_context(command, &mut child);
    *command = child;
}

#[cfg(target_os = "macos")]
fn probe_hook(command: &mut Command) {
    hook(command);
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
}

fn hook(command: &mut Command) {
    clean_environment(command, false);
    command.env("GIT_CONFIG_GLOBAL", "/dev/null");
    if let Some(templates) = TEMPLATES.get() {
        // The user's `git/attributes`, `git/ignore` and `git/config` are
        // looked for below this empty directory.
        command
            .env("GIT_TEMPLATE_DIR", templates)
            .env("XDG_CONFIG_HOME", templates);
    }
    // The start-up proof is not counted.
    let counted = PROVEN.load(Ordering::Acquire);
    match current() {
        Some((domain, scoped)) => {
            #[cfg(target_os = "macos")]
            git_child(&domain, command);
            #[cfg(not(target_os = "macos"))]
            domain.fence.confine_std_then(command, denied_in_child());
            if counted {
                if scoped { &CONFINED } else { &UNSCOPED }.fetch_add(1, Ordering::Relaxed);
            }
        }
        None => {
            // P6: never an unconfined git.
            refuse_std(command);
            if counted {
                REFUSED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The hook of the worker identity question (`rsid-core`, outside the kept
/// sandbox constructors): its own domain, built from the command itself. The
/// configuration paths are the worker's. Where no
/// domain can be built the command cannot start; the kept code then adds no
/// fallback identity, and nothing else depends on the answer.
fn identity_hook(command: &mut Command) {
    match Domain::for_identity(command) {
        Ok(domain) => {
            clean_environment(command, true);
            #[cfg(target_os = "macos")]
            {
                git_child(&domain, command);
                command
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
            }
            #[cfg(not(target_os = "macos"))]
            domain.fence.confine_std_then(command, denied_in_child());
            IDENTITY.fetch_add(1, Ordering::Relaxed);
        }
        Err(error) => {
            tracing::warn!(%error, "the worker identity question could not be confined; it does not run");
            refuse_std(command);
            REFUSED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The scope: the kept hardening of a command that targets a sandbox, on a
/// thread that carries the domain, so the git processes it starts itself
/// are confined as well.
fn harden_scope(command: &mut Command, harden: &mut (dyn FnMut(&mut Command) + Send)) {
    #[cfg(target_os = "macos")]
    match rsid_core::sandbox_git::unwrap_sandbox_exec(command) {
        rsid_core::sandbox_git::SandboxExecUnwrap::Wrapped { program, args } => {
            // #1620: reuse the shared three-way unwrapper while pinning the wrapper and payload to /usr/bin/sandbox-exec and discovered git.
            let Some(git) = GIT_PROGRAMS.get().and_then(|programs| programs.first()) else {
                refuse_std(command);
                return;
            };
            if command.get_program() != "/usr/bin/sandbox-exec" || program != git.as_os_str() {
                refuse_std(command);
                return;
            }
            let mut payload = Command::new("git");
            payload.args(args);
            copy_git_context(command, &mut payload);
            let Some((domain, _)) = current() else {
                refuse_std(command);
                return;
            };
            if !domain
                .bare_cwd
                .as_deref()
                .is_some_and(|bare| payload.get_current_dir() == Some(bare))
            {
                sync_scope(domain, || harden(&mut payload));
                copy_git_context(&payload, command);
            }
            return;
        }
        rsid_core::sandbox_git::SandboxExecUnwrap::MalformedSandboxExec => {
            refuse_std(command);
            return;
        }
        rsid_core::sandbox_git::SandboxExecUnwrap::Unwrapped => {}
    }
    if command.get_program() != "git" {
        // The hardening does nothing for another program.
        harden(command);
        return;
    }
    // An empty init directory or the daemon's own bare repo cannot
    // contain a worker tree. A UUID in the home is no reason to run
    // ls-files there. The constructor's environment, hardening and
    // pre_exec confinement still apply to the actual git operation.
    if DOMAIN
        .try_with(|domain| {
            domain
                .bare_cwd
                .as_deref()
                .is_some_and(|bare| command.get_current_dir() == Some(bare))
        })
        .unwrap_or(false)
    {
        return;
    }
    #[cfg(not(target_os = "macos"))]
    let confined = current().map(|(domain, _)| {
        domain
            .fence
            .run_confined(|| sync_scope(domain.clone(), || harden(&mut *command)))
    });
    // #1613: Seatbelt cannot confine a thread; every process the hardening starts passes the probe hook, which puts this domain on it.
    #[cfg(target_os = "macos")]
    let confined = current().map(|(domain, _)| {
        sync_scope(domain, || harden(&mut *command));
        std::io::Result::Ok(())
    });
    if !matches!(confined, Some(Ok(()))) {
        refuse_std(command);
        REFUSED.fetch_add(1, Ordering::Relaxed);
        tracing::error!(
            domain = confined.is_some(),
            "the hardening of a git command could not run confined; the command cannot start"
        );
    }
}

/// A real directory of the home, made private if absent; a link or a file in
/// its place is refused. `strict`: it must also be closed to other users and
/// hold nothing (the template directory). The canary's scratch is not held
/// to that: the kept probe makes it itself, with the default mode, and an
/// earlier run may have left entries in it.
fn private_directory(path: &Path, strict: bool) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    identity::check_not_old_harness(path).map_err(|foreign| foreign.to_string())?;
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("{}: {error}", path.display())),
    }
    let meta =
        std::fs::symlink_metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let empty = std::fs::read_dir(path)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .next()
        .is_none();
    if !meta.file_type().is_dir()
        || (strict && meta.permissions().mode() & 0o077 != 0)
        || (strict && !empty)
    {
        return Err(format!(
            "{} must be a real directory of the seed home{} (it is a link or a file, or it is open to others or holds something)",
            path.display(),
            if strict {
                ", closed to other users and empty"
            } else {
                ""
            }
        ));
    }
    Ok(())
}

/// At start-up, before any git runs: the empty template directory, the
/// scratch of the worker fence's canary, the hook and the scope, then the
/// proof on this host with this git that the kernel denies a confined git,
/// inside a scope and outside any.
///
/// # Errors
/// One of the two directories is not a private directory of the home (review
/// ec482ebf of #9521, `git_template_dir_not_symlink_checked`: the template
/// directory must also be empty), or the hook was already installed. A
/// failed proof is not an error of start-up: the daemon serves, [`status`]
/// says `kernel_confined: false`, and [`require`] refuses every launch and
/// turn that needs git.
pub fn install(home: &Path) -> Result<(), String> {
    let home = std::fs::canonicalize(home).map_err(|error| error.to_string())?;
    let templates = home.join("git-no-templates");
    private_directory(&templates, true)
        .map_err(|why| format!("the daemon's git template directory: {why}"))?;
    let canary = home.join(CANARY_SCRATCH);
    private_directory(&canary, false)
        .map_err(|why| format!("the worker fence canary's scratch: {why}"))?;
    let _ = TEMPLATES.set(templates.clone());
    let _ = CANARY.set(canary);
    store::install(&home)?;
    let _ = SEED_HOME.set(home);
    // What may be executed. If it cannot be found nothing is executable,
    // the proof below fails for want of a git, and [`require`] refuses.
    let _ = GIT_PROGRAMS.set(git_programs().unwrap_or_else(|why| {
        tracing::error!(%why, "what the daemon's git may execute could not be found; no git can start");
        Vec::new()
    }));
    #[cfg(not(target_os = "macos"))]
    let probe_hook = hook;
    if !rsid_leaf::worker_fs_isolation::canary::install_daemon_git_hook(hook)
        || !rsid_core::sandbox_git::install_daemon_probe_hook(probe_hook)
        || !git_worktree::install_daemon_git_hook(hook)
        || !git_worktree::install_daemon_git_scope(harden_scope)
        || !git_worktree::install_daemon_git_sandbox_scope(sandbox_scope)
        || !rsid_core::git_worker_identity::install_daemon_git_hook(identity_hook)
    {
        return Err("the daemon's git hook was already installed".into());
    }
    match prove(&templates) {
        Ok(()) => PROVEN.store(true, Ordering::Release),
        Err(why) => {
            tracing::error!(%why, "the daemon's git is NOT kernel-confined on this host; launches and turns that need git are refused")
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
const KERNEL_DENIAL: &str = "Permission denied";
// #1613: a Seatbelt denial is EPERM.
#[cfg(not(target_os = "linux"))]
const KERNEL_DENIAL: &str = "Operation not permitted";

/// The start-up proof, with the real constructor and the real git: `git
/// init` in the template directory, which no domain may write, must end with
/// the kernel's denial and leave nothing. Once inside a domain that may read
/// that directory, once outside any scope.
fn prove(templates: &Path) -> Result<(), String> {
    let canary = templates.join("canary");
    let attempt = || {
        git_worktree::git_command()
            .args(["init", "-q"])
            .arg(&canary)
            // The proof reads git's message: the same words in any locale
            // (review da6d4b66, `prove_locale_dependent`).
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output()
    };
    let denied = |which: &str, output: std::io::Result<std::process::Output>| {
        let output = output.map_err(|error| format!("{which}: git could not start: {error}"))?;
        let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if output.status.success() || canary.exists() || !message.contains(KERNEL_DENIAL) {
            return Err(format!(
                "{which}: `git init` was not denied by the kernel (exit {:?}, made: {}, said: {message})",
                output.status.code(),
                canary.exists()
            ));
        }
        Ok(())
    };
    let mut rules = Rules::system().map_err(|error| error.to_string())?;
    rules
        .add(templates, WriteRights::None)
        .map_err(|error| error.to_string())?;
    let domain = rules
        .build("the start-up proof".into())
        .map_err(|error| error.to_string())?;
    #[cfg(target_os = "macos")]
    {
        denied("inside a scope", sync_scope(Arc::clone(&domain), attempt))?;
        denied("outside any scope", attempt())?;
        prove_fork_denied(templates, &domain)
    }
    #[cfg(not(target_os = "macos"))]
    {
        denied("inside a scope", sync_scope(domain, attempt))?;
        denied("outside any scope", attempt())
    }
}

// #1618: Seatbelt applies in sandbox-exec after pre_exec, so prove fork denial post-apply in scoped and unscoped domains.
#[cfg(target_os = "macos")]
fn prove_fork_denied(templates: &Path, domain: &Arc<Domain>) -> Result<(), String> {
    let Some(git) = GIT_PROGRAMS.get().and_then(|programs| programs.first()) else {
        return Err("no discovered git binary for the fork-denial proof".into());
    };
    let alias = format!("alias.probe=!{}", git.display());
    let attempt = || {
        git_worktree::git_command()
            .current_dir(templates)
            .args(["-c", &alias, "probe", "--version"])
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output()
    };
    let denied = |which: &str, output: std::io::Result<std::process::Output>| {
        let output =
            output.map_err(|error| format!("{which}: fork probe could not start: {error}"))?;
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if output.status.success()
            || output.status.code().is_none_or(|code| code == 0)
            || !output.stdout.is_empty()
            || !stderr.contains("cannot fork")
            || !stderr.contains(KERNEL_DENIAL)
        {
            return Err(format!(
                "{which}: fork probe was not denied by the kernel (exit {:?}, stdout: {}, stderr: {stderr})",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout).trim()
            ));
        }
        Ok(())
    };
    denied("inside a scope", sync_scope(Arc::clone(domain), attempt))?;
    denied("outside any scope", attempt())
}

/// P6 at the door: `Ok` only when the hook and the scope are installed and
/// the start-up proof passed.
///
/// # Errors
/// Why the daemon's git is not confined on this host.
pub fn require() -> Result<(), Unconfinable> {
    if PROVEN.load(Ordering::Acquire) {
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    let fence = format!(
        "Landlock ABI {}",
        kernel_abi().map_or_else(|| "unavailable".to_string(), |abi| abi.to_string())
    );
    // #1613: name the macOS fence, not an ABI this host never has.
    #[cfg(target_os = "macos")]
    let fence = if rsid_leaf::worker_fs_isolation::landlock::available() {
        "Seatbelt available"
    } else {
        "Seatbelt unavailable: this daemon already runs under a profile"
    };
    Err(Unconfinable(format!(
        "the kernel does not confine this daemon's git ({fence}; the start-up proof did not pass, see the daemon's log)"
    )))
}

/// The domain a piece of work runs in, for the log.
pub fn describe(domain: &Domain) -> &str {
    &domain.what
}

/// What the health answer says about the daemon's own git.
pub fn status() -> serde_json::Value {
    serde_json::json!({
        // The user's and the system's git configuration, attributes and
        // templates are not read by the daemon's git.
        "configuration_isolated": git_worktree::daemon_git_hook_installed(),
        // True only when, at start-up, a git built by the kept constructor
        // was denied by the kernel, inside a scope and outside any. Every
        // later git proves its own domain in the child before `exec`, or
        // does not start.
        "kernel_confined": PROVEN.load(Ordering::Acquire),
        "landlock_abi": kernel_abi(),
        // Since start-up: commands the hook put a session's domain on;
        // commands built outside any scope, which may touch the worker
        // fence canary's scratch and nothing else; commands left unable to
        // start because no domain could be built.
        "confined_commands": CONFINED.load(Ordering::Relaxed),
        "unscoped_commands": UNSCOPED.load(Ordering::Relaxed),
        // The provider launch's question whether a sandbox has a commit
        // identity (`git config --get`, built in `rsid-core`): each ran in a
        // domain that reads that sandbox and the user's git configuration.
        "identity_commands": IDENTITY.load(Ordering::Relaxed),
        "refused_commands": REFUSED.load(Ordering::Relaxed),
    })
}

/// Whether `dir` lies in a git repository, or cannot be told: the question
/// a host without confinement asks before it refuses a launch.
pub fn has_repository(dir: &Path) -> bool {
    !matches!(Repository::of(dir), Ok(None))
}

// #9672: probes the ruleset itself, so the answer does not depend on which git the host has.
#[cfg(all(test, target_os = "linux"))]
#[allow(
    dead_code,
    reason = "only tests/daemon_git.rs calls this helper, in its own copy of this module"
)]
pub(super) fn under_system_rules<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    let domain = Rules::system()
        .and_then(|rules| rules.build("the system rules of every phase".into()))
        .unwrap();
    domain.fence.run_confined(work).unwrap()
}

/// Integration tests exercise the actual rules, independently of git's
/// command selection. The ELF loader itself can still map a readable ELF.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "only tests/daemon_git.rs calls this helper, in its own copy of this module"
)]
pub(super) fn check_execution_rules(origin: &Path, root: &Path) -> PathBuf {
    let programs = GIT_PROGRAMS.get().unwrap();
    let mut question = Command::new("git");
    question.current_dir(root).env_clear();
    // #1620: Mach-O has no PT_INTERP loader, so fall back to the git binary itself.
    let loader = programs.get(1).unwrap_or(&programs[0]);
    for domain in [
        Domain::for_repository(origin),
        Domain::for_allocation(origin, root),
        Domain::for_turn(origin, root),
        Domain::unscoped(),
        Domain::for_identity(&question),
    ] {
        check_domain_execution(&domain.unwrap());
    }
    loader.clone()
}

#[cfg(test)]
fn check_domain_execution(domain: &Domain) {
    let programs = GIT_PROGRAMS.get().unwrap();
    // #1620: ELF runs /usr/bin/true through PT_INTERP; Mach-O has no loader so it runs git --version.
    let (program, arg) = match programs.get(1) {
        Some(loader) => (loader, "/usr/bin/true"),
        None => (&programs[0], "--version"),
    };
    // Simulate reparenting before prctl. The same executable is allowed
    // with the right parent below, so the ruleset cannot mask a miss.
    #[cfg(target_os = "macos")]
    let mut orphan = domain.fence.command_then(program, || {
        check_parent_and_fence(nix::unistd::Pid::from_raw(-1))
    });
    #[cfg(not(target_os = "macos"))]
    let mut orphan = Command::new(program);
    orphan.env_clear().arg(arg);
    #[cfg(not(target_os = "macos"))]
    domain.fence.confine_std_then(&mut orphan, || {
        check_parent_and_fence(nix::unistd::Pid::from_raw(-1))
    });
    assert_eq!(
        orphan.output().unwrap_err().raw_os_error(),
        Some(nix::libc::ECHILD)
    );
    for path in ["/bin/sh", "/usr/bin/env", "/usr/bin/git-shell"] {
        if !Path::new(path).exists() {
            continue;
        }
        #[cfg(target_os = "macos")]
        {
            let mut attempt = domain.fence.command_then(path, denied_in_child());
            attempt.env_clear().stdin(std::process::Stdio::null());
            // #1620: reject sandbox_apply/profile failures and require an exec denial naming the disallowed path.
            let denied = attempt
                .output()
                .expect("sandbox-exec starts to refuse a disallowed program");
            let stderr = String::from_utf8_lossy(&denied.stderr);
            assert!(
                !denied.status.success(),
                "{}: {path}: {denied:?}",
                domain.what
            );
            assert!(
                !stderr.contains("sandbox_apply") && !stderr.contains(" profile"),
                "{}: {path}: profile init failed instead of exec denial: {stderr}",
                domain.what
            );
            assert!(
                stderr.contains(path) && stderr.contains(KERNEL_DENIAL),
                "{}: {path}: expected exec denial naming {path} and {KERNEL_DENIAL}: {stderr}",
                domain.what
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut attempt = Command::new(path);
            attempt.env_clear().stdin(std::process::Stdio::null());
            domain
                .fence
                .confine_std_then(&mut attempt, denied_in_child());
            let error = attempt
                .output()
                .expect_err("no general tool or interpreter may start");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{}: {path}",
                domain.what
            );
        }
    }
    #[cfg(target_os = "macos")]
    let mut mapped = domain.fence.command_then(program, denied_in_child());
    #[cfg(not(target_os = "macos"))]
    let mut mapped = Command::new(program);
    mapped.env_clear().arg(arg);
    #[cfg(not(target_os = "macos"))]
    domain
        .fence
        .confine_std_then(&mut mapped, denied_in_child());
    let allowed = mapped.output().unwrap();
    assert!(allowed.status.success(), "{}: {allowed:?}", domain.what);
}
