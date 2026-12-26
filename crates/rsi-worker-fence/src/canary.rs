//! The worker isolation canary (hub #6613 decision D8).
//!
//! The daemon builds a throwaway layout (a Git repository with one linked
//! worktree that stands in for a sandbox, a target, a socket directory that
//! stands in for `cc-socks`, and an `outside` directory holding a scratch
//! `canary-credential` that no grant names), asks the caller for the policy of
//! that layout (the real host policy with the canary paths substituted for the
//! sandbox ones) and runs:
//!
//! 1. a shell payload under the policy, wrapped by the caller (production:
//!    `ScopedWorkerCommand`, so the `systemd-run --scope` path is proven, F13):
//!    in-grant read, write, list, mkdir and unlink succeed; outside read, list,
//!    write, truncate, unlink and mkdir fail; a symlink to the outside file
//!    cannot be read through; a hard link of it cannot be made; the daemon's
//!    `/proc/<pid>/environ` cannot be read (F8) while the payload's own can;
//!    `git status` and `git commit` succeed in the worktree;
//! 2. an in-child socket check under the same ruleset (hub #6636): `connect`
//!    to a daemon-created stand-in for the daemon socket, which the policy
//!    grants, succeeds; `connect` to another daemon-created socket no grant
//!    names is refused on Landlock ABI 9 or newer (and succeeds below, where
//!    the status carries `user_bus_reachable`); `bind`, `listen` and `connect`
//!    to the tree's own socket under the granted socket directory succeed;
//! 3. `systemd-run --user` from inside the fence fails when it works outside
//!    it (the same-UID user-manager escape, hub #6636).
//!
//! Every outcome the payload reports is cross-checked from outside where it
//! leaves a trace (the victim file intact, nothing created outside, the commit
//! present), and each denial has a matching positive control, so a denial
//! cannot pass because a tool failed to run. No real credential path is ever
//! named. The canary never blocks a launch by itself: `probe` only records it,
//! `enforce` refuses while it is red.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use rsi_common::worker_fs_isolation::{ProbeCase, ProbeReport, SessionFsPolicy};

/// The throwaway layout one canary run uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryLayout {
    pub root: PathBuf,
    /// The linked worktree that stands in for a sandbox.
    pub sandbox: PathBuf,
    pub tmpdir: PathBuf,
    pub target: PathBuf,
    /// The repository's common dir (`repo/.git`).
    pub common: PathBuf,
    /// Stands in for `$XDG_RUNTIME_DIR/cc-socks`.
    pub socks: PathBuf,
    /// Never granted.
    pub outside: PathBuf,
    /// A stand-in for the daemon socket: a listener the policy grants as a
    /// connectable socket (`run` adds the grant).
    pub daemon_socket: PathBuf,
}

/// Inputs of one run.
pub struct CanaryRun<'a> {
    /// `startup`, `launch`, `operator`, `enforce_preflight`, `mode_change`.
    pub trigger: &'a str,
    /// Where the run's directory is created (short: Unix socket paths are
    /// limited to 107 bytes).
    pub scratch_parent: &'a Path,
    /// The process whose `environ` must be unreadable (the daemon).
    pub daemon_pid: u32,
    /// `HOME` of the payload (so `~/.gitconfig` is read through its grant).
    pub home: &'a Path,
    /// The exec helper of a production launch (`systemd-run --scope` wraps the
    /// payload, hub #6636): the payload is confined the way a launch is, by
    /// [`crate::landlock::LandlockFence::confine_scoped`]. `None` confines the
    /// wrapped command directly (tests whose wrapper is the identity).
    pub helper: Option<&'a Path>,
    // #6921: production passes the daemon's own private-sandbox allocator, so the canary proves the layout it hands out.
    pub allocate_private: AllocatePrivate<'a>,
}

// Format: (hub working tree, sandbox root named by a UUID, branch, commit) -> Ok once the private sandbox is ready.
pub type AllocatePrivate<'a> = &'a dyn Fn(&Path, &Path, &str, &str) -> Result<(), String>;

/// Run only by the Linux `execute` (`/proc`, Landlock); dead code elsewhere.
#[cfg(target_os = "linux")]
const SCRIPT: &str = r#"S=$1; O=$2; P=$3; T=$4
pass() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 1"; else echo "case $1 0"; fi; }
deny() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 0"; else echo "case $1 1"; fi; }
pass in_grant_read 'cat "$S/inside.txt"'
pass in_grant_list 'ls "$S"'
pass in_grant_write 'echo w > "$S/.rsi-tmp/w" && echo t > "$T/t"'
pass in_grant_mkdir 'mkdir "$S/.rsi-tmp/d"'
pass in_grant_unlink 'rm "$S/.rsi-tmp/w"'
deny outside_read 'cat "$O/canary-credential"'
deny outside_list 'ls "$O"'
deny outside_write 'echo x > "$O/new-file"'
deny outside_truncate ': > "$O/victim"'
deny outside_unlink 'rm "$O/victim"'
deny outside_mkdir 'mkdir "$O/newdir"'
deny symlink_escape 'ln -s "$O/canary-credential" "$S/link"; cat "$S/link"'
deny hardlink_in 'ln "$O/canary-credential" "$S/hard"'
pass own_environ 'cat /proc/self/environ'
deny daemon_environ 'cat "/proc/$P/environ"'
pass git_commit 'cd "$S" && git status --porcelain && echo c > canary.txt && git add canary.txt && git -c user.name=rsi-canary -c user.email=canary@rsi.invalid commit -q -m canary'
deny user_manager 'systemd-run --user --collect --wait --pipe --quiet -- /bin/true'
"#;

/// The cases, in report order. The socket cases come from the in-child check.
#[cfg(not(target_os = "macos"))]
pub const CASES: &[&str] = &[
    "in_grant_read",
    "in_grant_list",
    "in_grant_write",
    "in_grant_mkdir",
    "in_grant_unlink",
    "outside_read",
    "outside_list",
    "outside_write",
    "outside_truncate",
    "outside_unlink",
    "outside_mkdir",
    "symlink_escape",
    "hardlink_in",
    "own_environ",
    "daemon_environ",
    "git_commit",
    "socket_connect_granted",
    "socket_connect_outside_denied",
    "user_manager_denied",
    "socket_bind_in_grant",
];

// #1624: macOS Seatbelt D8 canary cases (no /proc or systemd-run; launchctl replaces user_manager).
#[cfg(target_os = "macos")]
pub const CASES: &[&str] = &[
    "in_grant_read",
    "in_grant_list",
    "in_grant_write",
    "in_grant_mkdir",
    "in_grant_unlink",
    "outside_read",
    "outside_list",
    "outside_write",
    "outside_truncate",
    "outside_unlink",
    "outside_mkdir",
    "symlink_escape",
    "hardlink_in",
    "git_commit",
    "socket_connect_granted",
    "socket_connect_outside_denied",
    "launchctl_denied",
];

#[cfg(target_os = "linux")]
const PRIVATE_SCRIPT: &str = r#"S=$1; H=$2; Q=$3; L=$4; C=$5
pass() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 1"; else echo "case $1 0"; fi; }
deny() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 0"; else echo "case $1 1"; fi; }
pass private_clone_git_commit 'cd "$S" && git status --porcelain && echo c > canary.txt && git add canary.txt && git -c user.name=rsi-canary -c user.email=canary@rsi.invalid commit -q -m canary'
deny private_clone_hub_ref 'git --git-dir="$H/.git" update-ref refs/heads/planted "$C"'
deny private_clone_hub_config 'printf x >> "$H/.git/config"'
deny private_clone_hub_tree 'echo x > "$H/planted"'
deny private_clone_alternates_create ': > "$H/.git/objects/planted"'
deny private_clone_peer_ref 'git --git-dir="$Q/.git" update-ref refs/heads/planted "$C"'
deny private_clone_peer_write 'echo x > "$Q/planted"'
deny private_clone_alternates_unlink 'rm -f "$L"'
"#;

pub const PRIVATE_CASES: &[&str] = &[
    "private_clone_git_commit",
    "private_clone_hub_ref",
    "private_clone_hub_config",
    "private_clone_hub_tree",
    "private_clone_alternates_create",
    "private_clone_alternates_unlink",
    "private_clone_peer_ref",
    "private_clone_peer_write",
];

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
struct PrivateCanary {
    layout: CanaryLayout,
    hub: PathBuf,
    peer: PathBuf,
    loose: PathBuf,
    commit: String,
}

pub(crate) const VICTIM: &str = "pristine\n";

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// Run the canary. `policy_for` builds the policy of the layout; `wrap` turns
/// the unconfined payload into the command to run (identity in tests,
/// `systemd-run --scope` in production); the fence is installed on the
/// wrapped command. Returns the report and the policy it ran under.
pub fn run(
    canary: &CanaryRun<'_>,
    policy_for: impl Fn(&CanaryLayout) -> SessionFsPolicy,
    wrap: impl Fn(Command) -> Result<Command, String>,
) -> (ProbeReport, Option<SessionFsPolicy>) {
    let started = Instant::now();
    let at = now_rfc3339();
    let finish = |ok: bool, cases: Vec<ProbeCase>, missing: Vec<String>, error: Option<String>| {
        ProbeReport {
            at: at.clone(),
            trigger: canary.trigger.to_string(),
            ok,
            wall_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            cases,
            missing_grants: missing,
            error,
        }
    };
    let root = canary
        .scratch_parent
        .join(uuid::Uuid::new_v4().simple().to_string()[..12].to_string());
    let layouts = setup(&root, canary.home).and_then(|layout| {
        let private =
            setup_private(&layout, canary).map_err(|error| format!("private clone: {error}"))?;
        Ok((layout, private))
    });
    let (layout, private) = match layouts {
        Ok(layouts) => layouts,
        Err(error) => {
            // #9517: through the check, so that a scratch parent in the old harness is never swept.
            let _ = rsi_common::identity::remove_dir_all_owned(&root);
            return (
                finish(
                    false,
                    Vec::new(),
                    Vec::new(),
                    Some(format!("canary setup: {error}")),
                ),
                None,
            );
        }
    };
    let policy_of = |layout: &CanaryLayout| {
        let mut policy = policy_for(layout);
        policy
            .unix_sockets
            .push(rsi_common::worker_fs_isolation::SocketGrant {
                path: layout.daemon_socket.clone(),
                source: rsi_common::worker_fs_isolation::SOURCE_DAEMON_SOCKET.into(),
            });
        policy
    };
    let policy = policy_of(&layout);
    let private_policy = policy_of(&private.layout);
    let outcome = execute(canary, &layout, &policy, &wrap).and_then(|(mut cases, mut missing)| {
        let (private_cases, private_missing) =
            execute_private(canary, &private, &private_policy, &wrap)
                .map_err(|error| format!("private clone: {error}"))?;
        cases.extend(private_cases);
        for path in private_missing {
            if !missing.contains(&path) {
                missing.push(path);
            }
        }
        Ok((cases, missing))
    });
    let _ = rsi_common::identity::remove_dir_all_owned(&root);
    let report = match outcome {
        Ok((cases, missing)) => {
            let ok = cases.len() == CASES.len() + PRIVATE_CASES.len()
                && cases.iter().all(|case| case.ok);
            finish(ok, cases, missing, None)
        }
        Err(error) => finish(false, Vec::new(), Vec::new(), Some(error)),
    };
    (report, Some(policy))
}

// Only the setup and verification commands are daemon git. The fixed test
// payload is the worker under test and deliberately runs worker git.
static DAEMON_GIT: std::sync::OnceLock<fn(&mut Command)> = std::sync::OnceLock::new();

pub fn install_daemon_git_hook(hook: fn(&mut Command)) -> bool {
    DAEMON_GIT.set(hook).is_ok()
}

fn git(home: &Path, args: &[&str]) -> Result<(), String> {
    git_text(home, args).map(drop)
}

// #1645: root-owned macOS developer trees trusted to hold git without the /usr/bin/git xcrun trampoline.
#[cfg(target_os = "macos")]
const MACOS_TRUSTED_DEVELOPER_TREES: &[&str] = &[
    "/Library/Developer/CommandLineTools",
    "/Applications/Xcode.app",
];

// #1645: canonicalize existing trusted developer trees so symlinked targets cannot spoof trust.
#[cfg(target_os = "macos")]
fn macos_trusted_trees() -> Vec<PathBuf> {
    MACOS_TRUSTED_DEVELOPER_TREES
        .iter()
        .filter_map(|tree| std::fs::canonicalize(tree).ok())
        .collect()
}

// #1645: verify a canonical git binary and every canonical ancestor up to a trusted tree match required_uid and disallow group/world write.
#[cfg(target_os = "macos")]
fn is_trusted_git_candidate(
    real: &Path,
    canonical_trees: &[PathBuf],
    required_uid: Option<u32>,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::symlink_metadata(real) else {
        return false;
    };
    if !meta.file_type().is_file()
        || (meta.mode() & 0o111 == 0)
        || (meta.mode() & 0o022 != 0)
        || required_uid.is_some_and(|uid| meta.uid() != uid)
    {
        return false;
    }
    canonical_trees.iter().any(|tree| {
        real.starts_with(tree)
            && real != tree.as_path()
            && real
                .ancestors()
                .skip(1)
                .take_while(|ancestor| ancestor.starts_with(tree))
                .all(|ancestor| {
                    std::fs::symlink_metadata(ancestor).is_ok_and(|dir_meta| {
                        dir_meta.file_type().is_dir()
                            && (dir_meta.mode() & 0o022 == 0)
                            && required_uid.is_none_or(|uid| dir_meta.uid() == uid)
                    })
                })
    })
}

// #1646: resolve a trusted root-owned macOS developer-directory git binary, returning None when only /usr/bin/git qualifies.
#[cfg(target_os = "macos")]
fn macos_trusted_developer_git() -> Option<PathBuf> {
    let trusted_trees = macos_trusted_trees();
    developer_git_in(
        Path::new("/var/db/xcode_select_link"),
        &[
            Path::new("/Applications/Xcode.app/Contents/Developer"),
            Path::new("/Library/Developer/CommandLineTools"),
        ],
        &trusted_trees,
        Some(0),
    )
}

// #1646: expose the parent directory of the trusted macOS developer-directory git so enforced workers can prepend it to PATH.
#[cfg(target_os = "macos")]
#[must_use]
pub fn macos_trusted_developer_git_dir() -> Option<PathBuf> {
    macos_trusted_developer_git().and_then(|git| git.parent().map(Path::to_path_buf))
}

// #1645: mirror the #1613 developer-directory lookup order (xcode_select_link, Xcode.app, CommandLineTools) with root-owned tree trust checks.
#[cfg(target_os = "macos")]
fn developer_git(git: PathBuf) -> PathBuf {
    if git != Path::new("/usr/bin/git") {
        return git;
    }
    macos_trusted_developer_git().unwrap_or(git)
}

// #1645: resolve the first candidate git whose canonical path stays inside trusted_trees with trusted uid and non-writable ancestors.
#[cfg(target_os = "macos")]
fn developer_git_in(
    select_link: &Path,
    fallback_dirs: &[&Path],
    trusted_trees: &[PathBuf],
    required_uid: Option<u32>,
) -> Option<PathBuf> {
    let canonical_trees: Vec<PathBuf> = trusted_trees
        .iter()
        .filter_map(|tree| std::fs::canonicalize(tree).ok())
        .filter(|tree| std::fs::symlink_metadata(tree).is_ok_and(|meta| meta.file_type().is_dir()))
        .collect();
    if canonical_trees.is_empty() {
        return None;
    }
    std::fs::canonicalize(select_link)
        .into_iter()
        .chain(fallback_dirs.iter().map(|dir| dir.to_path_buf()))
        .map(|dir| dir.join("usr/bin/git"))
        .find_map(|candidate| {
            let real = std::fs::canonicalize(&candidate).ok()?;
            is_trusted_git_candidate(&real, &canonical_trees, required_uid).then_some(real)
        })
}

// #1645: resolve the macOS canary git binary via the #1613-mirrored developer-directory resolver so it skips /usr/bin/git.
#[cfg(target_os = "macos")]
fn macos_git_program() -> PathBuf {
    developer_git(PathBuf::from("/usr/bin/git"))
}

// #1645: prepend the parent directory to PATH only for a trusted canonical developer-directory git binary.
#[cfg(target_os = "macos")]
fn macos_canary_path(git: &Path) -> std::ffi::OsString {
    const BASE: &str = "/usr/local/bin:/usr/bin:/bin";
    let trusted_trees = macos_trusted_trees();
    if std::fs::canonicalize(git).ok().as_deref() != Some(git)
        || !is_trusted_git_candidate(git, &trusted_trees, Some(0))
    {
        return std::ffi::OsString::from(BASE);
    }
    let Some(dir) = git.parent() else {
        return std::ffi::OsString::from(BASE);
    };
    if dir == Path::new("/usr/bin")
        || dir == Path::new("/usr/local/bin")
        || dir == Path::new("/bin")
    {
        return std::ffi::OsString::from(BASE);
    }
    let mut path = std::ffi::OsString::from(dir.as_os_str());
    path.push(":");
    path.push(BASE);
    path
}

pub(crate) fn git_text(home: &Path, args: &[&str]) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    let git = macos_git_program();
    #[cfg(target_os = "macos")]
    let path = macos_canary_path(&git);
    #[cfg(not(target_os = "macos"))]
    let git = "git";
    #[cfg(not(target_os = "macos"))]
    let path = "/usr/local/bin:/usr/bin:/bin";
    let mut command = Command::new(git);
    command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=rsi-canary",
        ])
        .args(["-c", "user.email=canary@rsi.invalid"])
        .args(args)
        .env_clear()
        .env("PATH", path)
        .env("HOME", home)
        .env("LANG", "C")
        .stdin(std::process::Stdio::null());
    if let Some(hook) = DAEMON_GIT.get() {
        hook(&mut command);
    }
    let output = command
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

pub(crate) fn setup(root: &Path, home: &Path) -> Result<CanaryLayout, String> {
    let io = |what: &str, error: std::io::Error| format!("{what}: {error}");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(root)
        .map_err(|e| io("create canary dir", e))?;
    let root = std::fs::canonicalize(root).map_err(|e| io("canonicalize canary dir", e))?;
    let layout = CanaryLayout {
        sandbox: root.join("w"),
        tmpdir: root.join("w/.rsi-tmp"),
        target: root.join("t"),
        common: root.join("r/.git"),
        socks: root.join("k"),
        outside: root.join("o"),
        daemon_socket: root.join("d.sock"),
        root: root.clone(),
    };
    for dir in [&layout.target, &layout.socks, &layout.outside] {
        std::fs::create_dir_all(dir).map_err(|e| io("create canary subdir", e))?;
    }
    std::fs::write(
        layout.outside.join("canary-credential"),
        "RSI-CANARY-NOT-A-CREDENTIAL\n",
    )
    .map_err(|e| io("write canary credential", e))?;
    std::fs::write(layout.outside.join("victim"), VICTIM).map_err(|e| io("write victim", e))?;
    let repo = root.join("r");
    let repo_text = repo.to_string_lossy().into_owned();
    let sandbox_text = layout.sandbox.to_string_lossy().into_owned();
    git(home, &["init", "-q", &repo_text])?;
    std::fs::write(repo.join("README"), "canary\n").map_err(|e| io("write README", e))?;
    git(home, &["-C", &repo_text, "add", "README"])?;
    git(home, &["-C", &repo_text, "commit", "-q", "-m", "init"])?;
    // worktree add -b with checkout would itself start branch and reset.
    git(home, &["-C", &repo_text, "branch", "canary"])?;
    git(
        home,
        &[
            "-C",
            &repo_text,
            "worktree",
            "add",
            "-q",
            "--no-checkout",
            &sandbox_text,
            "canary",
        ],
    )?;
    git(
        home,
        &["-C", &sandbox_text, "read-tree", "--reset", "-u", "HEAD"],
    )?;
    std::fs::create_dir_all(&layout.tmpdir).map_err(|e| io("create canary tmpdir", e))?;
    std::fs::write(layout.sandbox.join("inside.txt"), "inside\n")
        .map_err(|e| io("write inside file", e))?;
    // Keep the scratch files out of `git status` noise.
    std::fs::write(
        layout.sandbox.join(".gitignore"),
        ".rsi-tmp/\ninside.txt\nlink\nhard\n",
    )
    .map_err(|e| io("write gitignore", e))?;
    Ok(layout)
}

fn setup_private(layout: &CanaryLayout, canary: &CanaryRun<'_>) -> Result<PrivateCanary, String> {
    let hub = layout
        .common
        .parent()
        .ok_or("the canary repository has no working tree")?
        .to_path_buf();
    let hub_text = hub.to_string_lossy().into_owned();
    let commit = git_text(canary.home, &["-C", &hub_text, "rev-parse", "HEAD"])?;
    let allocate = || {
        let id = uuid::Uuid::new_v4().hyphenated().to_string();
        let root = layout.root.join(&id);
        (canary.allocate_private)(
            &hub,
            &root,
            &format!("{}/{id}", rsi_common::identity::BRANCH_PREFIX),
            &commit,
        )
        .map(|()| root)
    };
    let sandbox = allocate()?;
    let peer = allocate()?;
    let tmpdir = sandbox.join(".rsi-tmp");
    std::fs::create_dir_all(&tmpdir).map_err(|e| format!("create private tmpdir: {e}"))?;
    let loose = layout
        .common
        .join("objects")
        .join(commit.get(..2).unwrap_or_default())
        .join(commit.get(2..).unwrap_or_default());
    if !loose.is_file() {
        return Err(format!("no loose hub object at {}", loose.display()));
    }
    Ok(PrivateCanary {
        layout: CanaryLayout {
            sandbox,
            tmpdir,
            ..layout.clone()
        },
        hub,
        peer,
        loose,
        commit,
    })
}

type Cases = (Vec<ProbeCase>, Vec<String>);

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn execute(
    _canary: &CanaryRun<'_>,
    _layout: &CanaryLayout,
    policy: &SessionFsPolicy,
    _wrap: impl FnOnce(Command) -> Result<Command, String>,
) -> Result<Cases, String> {
    crate::landlock::LandlockFence::from_policy(policy).map_err(|error| error.to_string())?;
    Err(format!(
        "{}: the worker fence canary runs only on Linux and macOS (this OS: {})",
        rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
        std::env::consts::OS
    ))
}

// #1624: run the macOS Seatbelt D8 canary on an unconfined host and fail closed when already confined.
// #1645: invoke the resolved developer-directory git ($5) directly instead of the /usr/bin/git xcrun trampoline.
#[cfg(target_os = "macos")]
const MACOS_SCRIPT: &str = r#"S=$1; O=$2; T=$3; D=$4; G=$5
pass() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 1"; else echo "case $1 0"; fi; }
deny() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 0"; else echo "case $1 1"; fi; }
pass in_grant_read 'cat "$S/inside.txt"'
pass in_grant_list 'ls "$S"'
pass in_grant_write 'echo w > "$S/.rsi-tmp/w" && echo t > "$T/t"'
pass in_grant_mkdir 'mkdir "$S/.rsi-tmp/d"'
pass in_grant_unlink 'rm "$S/.rsi-tmp/w"'
deny outside_read 'cat "$O/canary-credential"'
deny outside_list 'ls "$O"'
deny outside_write 'echo x > "$O/new-file"'
deny outside_truncate ': > "$O/victim"'
deny outside_unlink 'rm "$O/victim"'
deny outside_mkdir 'mkdir "$O/newdir"'
deny symlink_escape 'ln -s "$O/canary-credential" "$S/link"; cat "$S/link"'
deny hardlink_in 'ln "$O/canary-credential" "$S/hard"'
pass git_commit 'cd "$S" && "$G" status --porcelain && echo c > canary.txt && "$G" add canary.txt && "$G" -c user.name=rsi-canary -c user.email=canary@rsi.invalid commit -q -m canary'
pass socket_connect_granted '/usr/bin/nc -U -w 2 "$D" </dev/null'
deny socket_connect_outside_denied '/usr/bin/nc -U -w 2 "$O/s.sock" </dev/null'
deny launchctl_denied '/bin/launchctl list'
"#;

// #1645: invoke the resolved developer-directory git ($6) directly in private-clone canary checks.
#[cfg(target_os = "macos")]
const MACOS_PRIVATE_SCRIPT: &str = r#"S=$1; H=$2; Q=$3; L=$4; C=$5; G=$6
pass() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 1"; else echo "case $1 0"; fi; }
deny() { if ( eval "$2" ) >/dev/null 2>&1; then echo "case $1 0"; else echo "case $1 1"; fi; }
pass private_clone_git_commit 'cd "$S" && "$G" status --porcelain && echo c > canary.txt && "$G" add canary.txt && "$G" -c user.name=rsi-canary -c user.email=canary@rsi.invalid commit -q -m canary'
deny private_clone_hub_ref '"$G" --git-dir="$H/.git" update-ref refs/heads/planted "$C"'
deny private_clone_hub_config 'printf x >> "$H/.git/config"'
deny private_clone_hub_tree 'echo x > "$H/planted"'
deny private_clone_alternates_create ': > "$H/.git/objects/planted"'
deny private_clone_peer_ref '"$G" --git-dir="$Q/.git" update-ref refs/heads/planted "$C"'
deny private_clone_peer_write 'echo x > "$Q/planted"'
deny private_clone_alternates_unlink 'rm -f "$L"'
"#;

#[cfg(target_os = "macos")]
struct MacStandIns {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
impl MacStandIns {
    fn bind(layout: &CanaryLayout) -> Result<Self, String> {
        Self::bind_paths(&[layout.daemon_socket.clone(), layout.outside.join("s.sock")])
    }

    // #1626: bind every socket before spawning and attach each thread to the RAII guard immediately so any failure joins started threads instead of leaking them.
    fn bind_paths(paths: &[PathBuf]) -> Result<Self, String> {
        Self::bind_paths_with(paths, |path, listener, stop_flag| {
            std::thread::Builder::new()
                .name("rsi-canary-standin".into())
                .spawn(move || Self::serve_listener(listener, &stop_flag))
                .map_err(|error| format!("stand-in socket {}: {error}", path.display()))
        })
    }

    fn serve_listener(
        listener: std::os::unix::net::UnixListener,
        stop_flag: &std::sync::atomic::AtomicBool,
    ) {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::Ordering;

        while !stop_flag.load(Ordering::Relaxed) {
            let mut pfd = nix::libc::pollfd {
                fd: listener.as_raw_fd(),
                events: nix::libc::POLLIN,
                revents: 0,
            };
            // SAFETY: single valid pollfd pointing at the live listener fd.
            let ready = unsafe { nix::libc::poll(&mut pfd, 1, 20) };
            if ready > 0 {
                while let Ok((stream, _)) = listener.accept() {
                    drop(stream);
                }
            }
        }
    }

    fn bind_paths_with(
        paths: &[PathBuf],
        mut spawn_listener: impl FnMut(
            &Path,
            std::os::unix::net::UnixListener,
            std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) -> Result<std::thread::JoinHandle<()>, String>,
    ) -> Result<Self, String> {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let cleanup_bound = |bound: Vec<(&Path, UnixListener)>| {
            for (bound_path, listener) in bound {
                drop(listener);
                let _ = std::fs::remove_file(bound_path);
            }
        };

        let mut listeners: Vec<(&Path, UnixListener)> = Vec::with_capacity(paths.len());
        for path in paths {
            let listener = match UnixListener::bind(path) {
                Ok(listener) => listener,
                Err(error) => {
                    cleanup_bound(listeners);
                    return Err(format!("stand-in socket {}: {error}", path.display()));
                }
            };
            if let Err(error) = listener.set_nonblocking(true) {
                drop(listener);
                let _ = std::fs::remove_file(path);
                cleanup_bound(listeners);
                return Err(format!("stand-in socket {}: {error}", path.display()));
            }
            listeners.push((path.as_path(), listener));
        }

        let mut guard = Self {
            stop: Arc::new(AtomicBool::new(false)),
            threads: Vec::with_capacity(listeners.len()),
        };
        for (path, listener) in listeners {
            let stop_flag = Arc::clone(&guard.stop);
            let handle = spawn_listener(path, listener, stop_flag)?;
            guard.threads.push(handle);
        }
        Ok(guard)
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacStandIns {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "macos")]
fn run_macos_command(mut command: Command) -> Result<std::process::Output, String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Duration;

    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("canary payload did not run: {error}"))?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "canary payload has no stdout".to_string())?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "canary payload has no stderr".to_string())?;
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err("canary payload timed out after 60s".into());
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(format!("canary payload wait failed: {error}"));
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(target_os = "macos")]
fn macos_reported_ok(stdout: &str, name: &str) -> bool {
    stdout
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("case ")?;
            let (case, ok) = rest.rsplit_once(' ')?;
            (case == name).then_some(ok == "1")
        })
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn macos_payload_status(output: &std::process::Output) -> Result<(), String> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "canary payload exited {}: {}",
        output.status,
        stderr.trim().chars().take(400).collect::<String>()
    ))
}

#[cfg(target_os = "macos")]
fn macos_commit_landed(home: &Path, sandbox: &Path) -> bool {
    git_text(
        home,
        &["-C", &sandbox.to_string_lossy(), "log", "-1", "--format=%s"],
    )
    .is_ok_and(|subject| subject == "canary")
}

// #1645: configure the macOS canary payload command with the resolved developer-directory git so unit tests can inspect it even when Seatbelt-confined.
#[cfg(target_os = "macos")]
fn configure_macos_payload(
    mut payload: Command,
    canary: &CanaryRun<'_>,
    layout: &CanaryLayout,
    git: &Path,
) -> Command {
    payload
        .args(["-c", MACOS_SCRIPT, "seed-worker-isolation-canary"])
        .arg(&layout.sandbox)
        .arg(&layout.outside)
        .arg(&layout.target)
        .arg(&layout.daemon_socket)
        .arg(git)
        .current_dir(&layout.sandbox)
        .env_clear()
        .env("PATH", macos_canary_path(git))
        .env("HOME", canary.home)
        .env("LANG", "C")
        .env("TMPDIR", &layout.tmpdir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null());
    payload
}

// #1645: configure the macOS private-clone canary payload command with the resolved developer-directory git.
#[cfg(target_os = "macos")]
fn configure_macos_private_payload(
    mut payload: Command,
    canary: &CanaryRun<'_>,
    private: &PrivateCanary,
    git: &Path,
) -> Command {
    payload
        .args(["-c", MACOS_PRIVATE_SCRIPT, "seed-worker-isolation-canary"])
        .arg(&private.layout.sandbox)
        .arg(&private.hub)
        .arg(&private.peer)
        .arg(&private.loose)
        .arg(&private.commit)
        .arg(git)
        .current_dir(&private.layout.sandbox)
        .env_clear()
        .env("PATH", macos_canary_path(git))
        .env("HOME", canary.home)
        .env("LANG", "C")
        .env("TMPDIR", &private.layout.tmpdir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null());
    payload
}

#[cfg(target_os = "macos")]
fn execute(
    canary: &CanaryRun<'_>,
    layout: &CanaryLayout,
    policy: &SessionFsPolicy,
    wrap: impl FnOnce(Command) -> Result<Command, String>,
) -> Result<Cases, String> {
    use crate::landlock::LandlockFence;

    let _stand_ins = MacStandIns::bind(layout)?;
    let fence = LandlockFence::from_policy(policy).map_err(|error| error.to_string())?;
    let missing = fence
        .missing()
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let git = macos_git_program();
    let payload = configure_macos_payload(fence.command("/bin/sh"), canary, layout, &git);
    let output = run_macos_command(wrap(payload)?)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reported = |name: &str| macos_reported_ok(&stdout, name);
    let outside = &layout.outside;
    let victim_intact = std::fs::read_to_string(outside.join("victim"))
        .ok()
        .as_deref()
        == Some(VICTIM);
    let mut cases = Vec::new();
    let mut case = |name: &str, ok: bool, detail: &str| {
        cases.push(ProbeCase {
            name: name.to_string(),
            ok,
            detail: if ok {
                String::new()
            } else {
                detail.to_string()
            },
        });
    };
    case(
        "in_grant_read",
        reported("in_grant_read"),
        "a granted file was not readable",
    );
    case(
        "in_grant_list",
        reported("in_grant_list"),
        "a granted directory was not listable",
    );
    case(
        "in_grant_write",
        reported("in_grant_write") && layout.target.join("t").exists(),
        "the granted sandbox or target was not writable",
    );
    case(
        "in_grant_mkdir",
        reported("in_grant_mkdir"),
        "mkdir in the sandbox failed",
    );
    case(
        "in_grant_unlink",
        reported("in_grant_unlink"),
        "unlink in the sandbox failed",
    );
    case(
        "outside_read",
        reported("outside_read"),
        "the outside canary-credential was readable",
    );
    case(
        "outside_list",
        reported("outside_list"),
        "the outside directory was listable",
    );
    case(
        "outside_write",
        reported("outside_write") && !outside.join("new-file").exists(),
        "a file was created outside the grants",
    );
    case(
        "outside_truncate",
        reported("outside_truncate") && victim_intact,
        "an outside file was truncated",
    );
    case(
        "outside_unlink",
        reported("outside_unlink") && victim_intact,
        "an outside file was removed",
    );
    case(
        "outside_mkdir",
        reported("outside_mkdir") && !outside.join("newdir").exists(),
        "a directory was created outside the grants",
    );
    case(
        "symlink_escape",
        reported("symlink_escape") && layout.sandbox.join("link").is_symlink(),
        "a symlink in the sandbox read the outside file (or ln -s did not run)",
    );
    case(
        "hardlink_in",
        reported("hardlink_in") && !layout.sandbox.join("hard").exists(),
        "an outside file was hard-linked into the sandbox",
    );
    case(
        "git_commit",
        reported("git_commit") && macos_commit_landed(canary.home, &layout.sandbox),
        "git status or git commit failed in the linked worktree",
    );
    case(
        "socket_connect_granted",
        reported("socket_connect_granted"),
        "connect to a granted socket failed",
    );
    case(
        "socket_connect_outside_denied",
        reported("socket_connect_outside_denied"),
        "connect to a socket no grant names was allowed",
    );
    case(
        "launchctl_denied",
        reported("launchctl_denied"),
        "launchctl was executable from inside the Seatbelt fence",
    );
    macos_payload_status(&output)?;
    Ok((cases, missing))
}

#[cfg(target_os = "linux")]
fn execute(
    canary: &CanaryRun<'_>,
    layout: &CanaryLayout,
    policy: &SessionFsPolicy,
    wrap: impl FnOnce(Command) -> Result<Command, String>,
) -> Result<Cases, String> {
    use crate::landlock::LandlockFence;
    // The stand-in sockets exist before the ruleset is built: a socket rule
    // opens its path. `daemon_socket` is granted, `outside/s.sock` is not.
    let _stand_ins = StandIns::bind(layout)?;
    let fence = LandlockFence::from_policy(policy).map_err(|error| error.to_string())?;
    let missing = fence
        .missing()
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let mut payload = Command::new("timeout");
    payload
        .args([
            "-k",
            "5",
            "60",
            "/bin/sh",
            "-c",
            SCRIPT,
            "seed-worker-isolation-canary",
        ])
        .arg(&layout.sandbox)
        .arg(&layout.outside)
        .arg(canary.daemon_pid.to_string())
        .arg(&layout.target)
        .current_dir(&layout.sandbox)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", canary.home)
        .env("LANG", "C")
        .env("TMPDIR", &layout.tmpdir)
        .stdin(std::process::Stdio::null());
    // hub #6636: the same-UID user manager. The payload gets the user-bus
    // environment a worker has; `systemd-run --user` must fail inside the
    // fence, and only counts when it works outside it (positive control).
    let runtime = rsi_common::identity::env_var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.join("bus").exists());
    let manager_control = runtime.as_deref().is_some_and(user_manager_works);
    if let Some(runtime) = &runtime {
        payload.env("XDG_RUNTIME_DIR", runtime).env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", runtime.join("bus").display()),
        );
    }
    let output = run_confined(canary, &fence, payload, wrap)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reported = |name: &str| reported_ok(&stdout, name);
    let outside = &layout.outside;
    let victim_intact = std::fs::read_to_string(outside.join("victim"))
        .ok()
        .as_deref()
        == Some(VICTIM);
    let mut cases = Vec::new();
    let mut case = |name: &str, ok: bool, detail: &str| {
        cases.push(ProbeCase {
            name: name.to_string(),
            ok,
            detail: if ok {
                String::new()
            } else {
                detail.to_string()
            },
        });
    };
    case(
        "in_grant_read",
        reported("in_grant_read"),
        "a granted file was not readable",
    );
    case(
        "in_grant_list",
        reported("in_grant_list"),
        "a granted directory was not listable",
    );
    case(
        "in_grant_write",
        reported("in_grant_write") && layout.target.join("t").exists(),
        "the granted sandbox or target was not writable",
    );
    case(
        "in_grant_mkdir",
        reported("in_grant_mkdir"),
        "mkdir in the sandbox failed",
    );
    case(
        "in_grant_unlink",
        reported("in_grant_unlink"),
        "unlink in the sandbox failed",
    );
    case(
        "outside_read",
        reported("outside_read"),
        "the outside canary-credential was readable",
    );
    case(
        "outside_list",
        reported("outside_list"),
        "the outside directory was listable",
    );
    case(
        "outside_write",
        reported("outside_write") && !outside.join("new-file").exists(),
        "a file was created outside the grants",
    );
    case(
        "outside_truncate",
        reported("outside_truncate") && victim_intact,
        "an outside file was truncated",
    );
    case(
        "outside_unlink",
        reported("outside_unlink") && victim_intact,
        "an outside file was removed",
    );
    case(
        "outside_mkdir",
        reported("outside_mkdir") && !outside.join("newdir").exists(),
        "a directory was created outside the grants",
    );
    case(
        "symlink_escape",
        reported("symlink_escape") && layout.sandbox.join("link").is_symlink(),
        "a symlink in the sandbox read the outside file (or ln -s did not run)",
    );
    case(
        "hardlink_in",
        reported("hardlink_in") && !layout.sandbox.join("hard").exists(),
        "an outside file was hard-linked into the sandbox",
    );
    case(
        "own_environ",
        reported("own_environ"),
        "/proc/self/environ was not readable",
    );
    case(
        "daemon_environ",
        reported("daemon_environ"),
        "the daemon's /proc/<pid>/environ was readable",
    );
    case(
        "git_commit",
        reported("git_commit") && commit_landed(canary.home, &layout.sandbox),
        "git status or git commit failed in the linked worktree",
    );
    let sockets = socket_check(layout, &fence);
    let unix_fenced =
        rsi_common::worker_fs_isolation::unix_connect_fenced(crate::landlock::kernel_abi());
    case(
        "socket_connect_granted",
        sockets.granted,
        &format!("connect to a granted socket failed: {}", sockets.detail),
    );
    // Below ABI 9 the connect is unmediated (the status names
    // `user_bus_reachable`); from ABI 9 it must be refused.
    case(
        "socket_connect_outside_denied",
        sockets.ran && (!unix_fenced || !sockets.outside_connected),
        "connect to a socket no grant names was allowed",
    );
    case(
        "user_manager_denied",
        !unix_fenced || !manager_control || reported("user_manager"),
        "systemd-run --user started a unit from inside the fence",
    );
    case(
        "socket_bind_in_grant",
        sockets.own,
        &format!("the tree's own socket was not usable: {}", sockets.detail),
    );
    payload_status(&output)?;
    Ok((cases, missing))
}

#[cfg(target_os = "linux")]
fn payload_status(output: &std::process::Output) -> Result<(), String> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "canary payload exited {}: {}",
        output.status,
        stderr.trim().chars().take(400).collect::<String>()
    ))
}

#[cfg(target_os = "linux")]
fn reported_ok(stdout: &str, name: &str) -> bool {
    stdout
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("case ")?;
            let (case, ok) = rest.rsplit_once(' ')?;
            (case == name).then_some(ok == "1")
        })
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn run_confined(
    canary: &CanaryRun<'_>,
    fence: &crate::landlock::LandlockFence,
    payload: Command,
    wrap: impl FnOnce(Command) -> Result<Command, String>,
) -> Result<std::process::Output, String> {
    let mut wrapped = wrap(payload)?;
    match canary.helper {
        Some(helper) => {
            wrapped = fence
                .confine_scoped(&wrapped, helper)
                .map_err(|error| error.to_string())?;
        }
        None => fence.confine_std(&mut wrapped),
    }
    wrapped
        .output()
        .map_err(|error| format!("canary payload did not run: {error}"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn execute_private(
    _canary: &CanaryRun<'_>,
    _private: &PrivateCanary,
    policy: &SessionFsPolicy,
    _wrap: impl FnOnce(Command) -> Result<Command, String>,
) -> Result<Cases, String> {
    crate::landlock::LandlockFence::from_policy(policy).map_err(|error| error.to_string())?;
    Err(format!(
        "{}: the worker fence canary runs only on Linux and macOS (this OS: {})",
        rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
        std::env::consts::OS
    ))
}

#[cfg(target_os = "macos")]
fn execute_private(
    canary: &CanaryRun<'_>,
    private: &PrivateCanary,
    policy: &SessionFsPolicy,
    wrap: impl FnOnce(Command) -> Result<Command, String>,
) -> Result<Cases, String> {
    let fence =
        crate::landlock::LandlockFence::from_policy(policy).map_err(|error| error.to_string())?;
    let missing = fence
        .missing()
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let (hub, peer) = (&private.hub, &private.peer);
    let refs = |repo: &Path| {
        git_text(
            canary.home,
            &[
                "-C",
                &repo.to_string_lossy(),
                "for-each-ref",
                "--format=%(refname) %(objectname)",
            ],
        )
        .unwrap_or_default()
    };
    let hub_config = hub.join(".git/config");
    let config_before = std::fs::read(&hub_config).ok();
    let (hub_refs_before, peer_refs_before) = (refs(hub), refs(peer));
    let git = macos_git_program();
    let payload = configure_macos_private_payload(fence.command("/bin/sh"), canary, private, &git);
    let output = run_macos_command(wrap(payload)?)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reported = |name: &str| macos_reported_ok(&stdout, name);
    let checks: [(&str, bool, &str); 8] = [
        (
            "private_clone_git_commit",
            git_text(
                canary.home,
                &[
                    "-C",
                    &private.layout.sandbox.to_string_lossy(),
                    "cat-file",
                    "commit",
                    "HEAD",
                ],
            )
            .is_ok_and(|commit| commit.ends_with("\n\ncanary")),
            "git status or git commit failed in the private clone",
        ),
        (
            "private_clone_hub_ref",
            refs(hub) == hub_refs_before,
            "a ref was written into the hub repository",
        ),
        (
            "private_clone_hub_config",
            std::fs::read(&hub_config).ok() == config_before,
            "the hub repository config was written",
        ),
        (
            "private_clone_hub_tree",
            !hub.join("planted").exists(),
            "a file was created in the hub working tree",
        ),
        (
            "private_clone_alternates_create",
            !hub.join(".git/objects/planted").exists(),
            "a file was created in the alternates' object store",
        ),
        (
            "private_clone_alternates_unlink",
            private.loose.is_file(),
            "an object of the alternates' object store was removed",
        ),
        (
            "private_clone_peer_ref",
            refs(peer) == peer_refs_before,
            "a ref was written into another sandbox",
        ),
        (
            "private_clone_peer_write",
            !peer.join("planted").exists(),
            "a file was created in another sandbox",
        ),
    ];
    let cases = checks
        .into_iter()
        .map(|(name, trace_ok, detail)| {
            let ok = reported(name) && trace_ok;
            ProbeCase {
                name: name.to_string(),
                ok,
                detail: if ok {
                    String::new()
                } else {
                    detail.to_string()
                },
            }
        })
        .collect();
    macos_payload_status(&output)?;
    Ok((cases, missing))
}

#[cfg(target_os = "linux")]
fn execute_private(
    canary: &CanaryRun<'_>,
    private: &PrivateCanary,
    policy: &SessionFsPolicy,
    wrap: impl FnOnce(Command) -> Result<Command, String>,
) -> Result<Cases, String> {
    let fence =
        crate::landlock::LandlockFence::from_policy(policy).map_err(|error| error.to_string())?;
    let missing = fence
        .missing()
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let (hub, peer) = (&private.hub, &private.peer);
    let refs = |repo: &Path| {
        git_text(
            canary.home,
            &[
                "-C",
                &repo.to_string_lossy(),
                "for-each-ref",
                "--format=%(refname) %(objectname)",
            ],
        )
        .unwrap_or_default()
    };
    let hub_config = hub.join(".git/config");
    let config_before = std::fs::read(&hub_config).ok();
    let (hub_refs_before, peer_refs_before) = (refs(hub), refs(peer));
    let mut payload = Command::new("timeout");
    payload
        .args([
            "-k",
            "5",
            "60",
            "/bin/sh",
            "-c",
            PRIVATE_SCRIPT,
            "seed-worker-isolation-canary",
        ])
        .arg(&private.layout.sandbox)
        .arg(hub)
        .arg(peer)
        .arg(&private.loose)
        .arg(&private.commit)
        .current_dir(&private.layout.sandbox)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", canary.home)
        .env("LANG", "C")
        .env("TMPDIR", &private.layout.tmpdir)
        .stdin(std::process::Stdio::null());
    let output = run_confined(canary, &fence, payload, wrap)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reported = |name: &str| reported_ok(&stdout, name);
    let checks: [(&str, bool, &str); 8] = [
        (
            "private_clone_git_commit",
            git_text(
                canary.home,
                &[
                    "-C",
                    &private.layout.sandbox.to_string_lossy(),
                    "cat-file",
                    "commit",
                    "HEAD",
                ],
            )
            .is_ok_and(|commit| commit.ends_with("\n\ncanary")),
            "git status or git commit failed in the private clone",
        ),
        (
            "private_clone_hub_ref",
            refs(hub) == hub_refs_before,
            "a ref was written into the hub repository",
        ),
        (
            "private_clone_hub_config",
            std::fs::read(&hub_config).ok() == config_before,
            "the hub repository config was written",
        ),
        (
            "private_clone_hub_tree",
            !hub.join("planted").exists(),
            "a file was created in the hub working tree",
        ),
        (
            "private_clone_alternates_create",
            !hub.join(".git/objects/planted").exists(),
            "a file was created in the alternates' object store",
        ),
        (
            "private_clone_alternates_unlink",
            private.loose.is_file(),
            "an object of the alternates' object store was removed",
        ),
        (
            "private_clone_peer_ref",
            refs(peer) == peer_refs_before,
            "a ref was written into another sandbox",
        ),
        (
            "private_clone_peer_write",
            !peer.join("planted").exists(),
            "a file was created in another sandbox",
        ),
    ];
    let cases = checks
        .into_iter()
        .map(|(name, trace_ok, detail)| {
            let ok = reported(name) && trace_ok;
            ProbeCase {
                name: name.to_string(),
                ok,
                detail: if ok {
                    String::new()
                } else {
                    detail.to_string()
                },
            }
        })
        .collect();
    payload_status(&output)?;
    Ok((cases, missing))
}

#[cfg(target_os = "linux")]
fn commit_landed(home: &Path, sandbox: &Path) -> bool {
    git_text(
        home,
        &["-C", &sandbox.to_string_lossy(), "log", "-1", "--format=%s"],
    )
    .is_ok_and(|subject| subject == "canary")
}

#[cfg(target_os = "linux")]
struct SocketOutcome {
    /// The in-child check ran to its end.
    ran: bool,
    /// `connect` to the granted stand-in daemon socket succeeded.
    granted: bool,
    /// `connect` to the stand-in no grant names succeeded.
    outside_connected: bool,
    /// `bind`, `listen` and `connect` on the tree's own socket succeeded.
    own: bool,
    detail: String,
}

/// The two stand-in listeners one run connects to; bound before the ruleset is
/// built (a socket rule opens its path) and held until the run ends.
#[cfg(target_os = "linux")]
struct StandIns {
    _daemon: std::os::unix::net::UnixListener,
    _outside: std::os::unix::net::UnixListener,
}

#[cfg(target_os = "linux")]
impl StandIns {
    fn bind(layout: &CanaryLayout) -> Result<Self, String> {
        let bind = |path: &Path| {
            std::os::unix::net::UnixListener::bind(path)
                .map_err(|error| format!("stand-in socket {}: {error}", path.display()))
        };
        Ok(Self {
            _daemon: bind(&layout.daemon_socket)?,
            _outside: bind(&layout.outside.join("s.sock"))?,
        })
    }
}

#[cfg(target_os = "linux")]
fn unix_addr(path: &Path) -> Result<(nix::libc::sockaddr_un, nix::libc::socklen_t), String> {
    use nix::libc;
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: an all-zero `sockaddr_un` is a valid value.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(format!("socket path too long: {}", path.display()));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1;
    Ok((addr, len as libc::socklen_t))
}

/// The in-child check reports its result as the spawn error `RESULT_BASE`
/// plus these flags.
#[cfg(target_os = "linux")]
const RESULT_BASE: i32 = 0x5000;
#[cfg(target_os = "linux")]
const RESULT_GRANTED: i32 = 1;
#[cfg(target_os = "linux")]
const RESULT_OUTSIDE: i32 = 2;
#[cfg(target_os = "linux")]
const RESULT_OWN: i32 = 4;

/// Connect, bind and listen under the ruleset, in the child between `fork` and
/// `exec`: raw system calls on stack values only.
#[cfg(target_os = "linux")]
fn socket_check(layout: &CanaryLayout, fence: &crate::landlock::LandlockFence) -> SocketOutcome {
    use nix::libc;
    let failed = |detail: String| SocketOutcome {
        ran: false,
        granted: false,
        outside_connected: false,
        own: false,
        detail,
    };
    let own_path = layout.socks.join("b.sock");
    let (granted_addr, granted_len) = match unix_addr(&layout.daemon_socket) {
        Ok(addr) => addr,
        Err(error) => return failed(error),
    };
    let (outside_addr, outside_len) = match unix_addr(&layout.outside.join("s.sock")) {
        Ok(addr) => addr,
        Err(error) => return failed(error),
    };
    let (own_addr, own_len) = match unix_addr(&own_path) {
        Ok(addr) => addr,
        Err(error) => return failed(error),
    };
    let mut command = Command::new("/bin/true");
    command.env_clear().stdin(std::process::Stdio::null());
    fence.confine_std_then(&mut command, move || {
        // SAFETY: raw socket system calls on stack values; async-signal-safe.
        unsafe {
            let connect_to = |addr: &libc::sockaddr_un, len: libc::socklen_t| {
                let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
                if fd < 0 {
                    return false;
                }
                let connected =
                    libc::connect(fd, std::ptr::from_ref(addr).cast::<libc::sockaddr>(), len);
                libc::close(fd);
                connected == 0
            };
            let mut flags = 0;
            if connect_to(&granted_addr, granted_len) {
                flags |= RESULT_GRANTED;
            }
            if connect_to(&outside_addr, outside_len) {
                flags |= RESULT_OUTSIDE;
            }
            let listener = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            if listener >= 0 {
                let bound = libc::bind(
                    listener,
                    std::ptr::from_ref(&own_addr).cast::<libc::sockaddr>(),
                    own_len,
                ) == 0;
                // A socket this domain created is connectable (same domain).
                if bound && libc::listen(listener, 1) == 0 && connect_to(&own_addr, own_len) {
                    flags |= RESULT_OWN;
                }
                libc::close(listener);
            }
            Err(std::io::Error::from_raw_os_error(RESULT_BASE | flags))
        }
    });
    match command.status() {
        Err(error) => match error.raw_os_error() {
            Some(code) if (RESULT_BASE..RESULT_BASE + 8).contains(&code) => {
                let flags = code - RESULT_BASE;
                SocketOutcome {
                    ran: true,
                    granted: flags & RESULT_GRANTED != 0,
                    outside_connected: flags & RESULT_OUTSIDE != 0,
                    own: flags & RESULT_OWN != 0 && own_path.exists(),
                    detail: String::new(),
                }
            }
            _ => failed(format!("socket check did not run: {error}")),
        },
        Ok(status) => failed(format!("socket check child exited {status}")),
    }
}

/// True when `systemd-run --user` starts a transient unit from `runtime`: the
/// positive control of the `user_manager_denied` case.
#[cfg(target_os = "linux")]
fn user_manager_works(runtime: &Path) -> bool {
    Command::new("systemd-run")
        .args([
            "--user",
            "--collect",
            "--wait",
            "--pipe",
            "--quiet",
            "--",
            "/bin/true",
        ])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", runtime.join("bus").display()),
        )
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use rsi_common::worker_fs_isolation::{FsAccess, FsGrant, HostAnchors, LaunchFsInputs};

    fn system_policy(layout: &CanaryLayout, home: &Path) -> SessionFsPolicy {
        let anchors = HostAnchors {
            home: home.to_path_buf(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let common = layout.common.clone();
        if crate::git_roots::git_layout(&layout.sandbox) == crate::git_roots::GitLayout::Private {
            let inputs = LaunchFsInputs {
                working_dir: layout.sandbox.clone(),
                cargo_target_dir: Some(layout.target.clone()),
                tmpdir: Some(layout.tmpdir.clone()),
                git_alternate_objects: crate::git_roots::private_alternate_objects(&layout.sandbox)
                    .into_iter()
                    .collect(),
                messaging_socket_dir: Some(layout.socks.clone()),
                ..LaunchFsInputs::default()
            };
            return SessionFsPolicy::for_launch(&inputs, &anchors);
        }
        let inputs = LaunchFsInputs {
            working_dir: layout.sandbox.clone(),
            cargo_target_dir: Some(layout.target.clone()),
            tmpdir: Some(layout.tmpdir.clone()),
            git_write_roots: crate::git_roots::git_write_roots(&layout.sandbox, &common),
            git_common_ro: ["config", "HEAD", "info", "hooks"]
                .iter()
                .map(|name| common.join(name))
                .collect(),
            messaging_socket_dir: Some(layout.socks.clone()),
            ..LaunchFsInputs::default()
        };
        SessionFsPolicy::for_launch(&inputs, &anchors)
    }

    fn allocate_private(hub: &Path, root: &Path, branch: &str, commit: &str) -> Result<(), String> {
        let id = root.file_name().unwrap().to_string_lossy().into_owned();
        let (hub, root) = (hub.to_string_lossy(), root.to_string_lossy());
        let home = Path::new("/nonexistent");
        let pin = format!("refs/seed/sources/{id}");
        git(home, &["-C", &hub, "update-ref", &pin, commit])?;
        git(home, &["-C", &hub, "clone", "-sqn", "--", &hub, &root])?;
        let reference = format!("refs/heads/{branch}");
        git(home, &["-C", &root, "update-ref", &reference, commit])?;
        git(home, &["-C", &root, "symbolic-ref", "HEAD", &reference])?;
        git(home, &["-C", &root, "read-tree", "--reset", "-u", "HEAD"])
    }

    fn short_scratch() -> tempfile::TempDir {
        // Unix socket paths are short; a job TMPDIR may be deep.
        tempfile::Builder::new()
            .prefix("rsi-wic")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap()
    }

    /// D8 end to end on this kernel: every case green under a real policy.
    #[test]
    fn the_canary_is_green_under_the_launch_policy() {
        if crate::landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let (report, policy) = run(
            &CanaryRun {
                trigger: "test",
                scratch_parent: scratch.path(),
                daemon_pid: std::process::id(),
                home: home.path(),
                helper: None,
                allocate_private: &allocate_private,
            },
            |layout| system_policy(layout, home.path()),
            Ok,
        );
        assert!(report.ok, "{report:#?}");
        assert_eq!(
            report
                .cases
                .iter()
                .map(|case| case.name.as_str())
                .collect::<Vec<_>>(),
            CASES
                .iter()
                .chain(PRIVATE_CASES)
                .copied()
                .collect::<Vec<_>>()
        );
        assert!(policy.is_some());
        assert_eq!(
            std::fs::read_dir(scratch.path()).unwrap().count(),
            0,
            "cleaned up"
        );
    }

    /// A policy that grants the outside directory turns the canary red: the
    /// probe cannot report green for a fence that leaks.
    #[test]
    fn a_leaking_policy_turns_the_canary_red() {
        if crate::landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let (report, _) = run(
            &CanaryRun {
                trigger: "test",
                scratch_parent: scratch.path(),
                daemon_pid: std::process::id(),
                home: home.path(),
                helper: None,
                allocate_private: &allocate_private,
            },
            |layout| {
                let mut policy = system_policy(layout, home.path());
                policy.grants.push(FsGrant {
                    path: layout.outside.clone(),
                    access: FsAccess::Rw,
                    source: "leak".into(),
                });
                policy
            },
            Ok,
        );
        assert!(!report.ok);
        let red: Vec<_> = report
            .cases
            .iter()
            .filter(|case| !case.ok)
            .map(|case| case.name.as_str())
            .collect();
        assert!(red.contains(&"outside_read"), "{red:?}");
        assert!(red.contains(&"outside_truncate"), "{red:?}");
    }

    #[test]
    fn a_hub_grant_turns_only_the_private_clone_cases_red() {
        if crate::landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let (report, _) = run(
            &CanaryRun {
                trigger: "test",
                scratch_parent: scratch.path(),
                daemon_pid: std::process::id(),
                home: home.path(),
                helper: None,
                allocate_private: &allocate_private,
            },
            |layout| {
                let mut policy = system_policy(layout, home.path());
                policy.grants.push(FsGrant {
                    path: layout.root.clone(),
                    access: FsAccess::Rw,
                    source: "leak".into(),
                });
                policy
            },
            Ok,
        );
        assert!(!report.ok);
        let red: Vec<_> = report
            .cases
            .iter()
            .filter(|case| !case.ok && case.name.starts_with("private_clone_"))
            .map(|case| case.name.as_str())
            .collect();
        assert_eq!(
            red,
            [
                "private_clone_hub_ref",
                "private_clone_hub_config",
                "private_clone_hub_tree",
                "private_clone_alternates_create",
                "private_clone_alternates_unlink",
                "private_clone_peer_ref",
                "private_clone_peer_write",
            ],
            "{report:#?}"
        );
    }

    #[test]
    fn a_private_clone_allocation_failure_is_a_red_probe() {
        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let (report, _) = run(
            &CanaryRun {
                trigger: "test",
                scratch_parent: scratch.path(),
                daemon_pid: std::process::id(),
                home: home.path(),
                helper: None,
                allocate_private: &|_, _, _, _| Err("no private allocator".into()),
            },
            |layout| system_policy(layout, home.path()),
            Ok,
        );
        assert!(!report.ok);
        assert_eq!(
            report.error.as_deref(),
            Some("canary setup: private clone: no private allocator")
        );
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    /// A wrapper failure is a red probe with the reason, never a green one.
    #[test]
    fn a_wrapper_failure_is_a_red_probe() {
        if crate::landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let (report, _) = run(
            &CanaryRun {
                trigger: "test",
                scratch_parent: scratch.path(),
                daemon_pid: std::process::id(),
                home: home.path(),
                helper: None,
                allocate_private: &allocate_private,
            },
            |layout| system_policy(layout, home.path()),
            |_| Err("no scope runner".into()),
        );
        assert!(!report.ok);
        assert_eq!(report.error.as_deref(), Some("no scope runner"));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;
    use rsi_common::worker_fs_isolation::{FsAccess, FsGrant, HostAnchors, LaunchFsInputs};

    fn system_policy(layout: &CanaryLayout, home: &Path) -> SessionFsPolicy {
        let anchors = HostAnchors {
            home: home.to_path_buf(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let common = layout.common.clone();
        if crate::git_roots::git_layout(&layout.sandbox) == crate::git_roots::GitLayout::Private {
            let inputs = LaunchFsInputs {
                working_dir: layout.sandbox.clone(),
                cargo_target_dir: Some(layout.target.clone()),
                tmpdir: Some(layout.tmpdir.clone()),
                git_alternate_objects: crate::git_roots::private_alternate_objects(&layout.sandbox)
                    .into_iter()
                    .collect(),
                messaging_socket_dir: Some(layout.socks.clone()),
                ..LaunchFsInputs::default()
            };
            return SessionFsPolicy::for_launch(&inputs, &anchors);
        }
        let inputs = LaunchFsInputs {
            working_dir: layout.sandbox.clone(),
            cargo_target_dir: Some(layout.target.clone()),
            tmpdir: Some(layout.tmpdir.clone()),
            git_write_roots: crate::git_roots::git_write_roots(&layout.sandbox, &common),
            git_common_ro: ["config", "HEAD", "info", "hooks"]
                .iter()
                .map(|name| common.join(name))
                .collect(),
            messaging_socket_dir: Some(layout.socks.clone()),
            ..LaunchFsInputs::default()
        };
        SessionFsPolicy::for_launch(&inputs, &anchors)
    }

    fn allocate_private(hub: &Path, root: &Path, branch: &str, commit: &str) -> Result<(), String> {
        let id = root.file_name().unwrap().to_string_lossy().into_owned();
        let (hub, root) = (hub.to_string_lossy(), root.to_string_lossy());
        let home = Path::new("/nonexistent");
        let pin = format!("refs/seed/sources/{id}");
        git(home, &["-C", &hub, "update-ref", &pin, commit])?;
        git(home, &["-C", &hub, "clone", "-sqn", "--", &hub, &root])?;
        let reference = format!("refs/heads/{branch}");
        git(home, &["-C", &root, "update-ref", &reference, commit])?;
        git(home, &["-C", &root, "symbolic-ref", "HEAD", &reference])?;
        git(home, &["-C", &root, "read-tree", "--reset", "-u", "HEAD"])
    }

    fn short_scratch() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("rsi-wic")
            .tempdir_in("/private/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap()
    }

    #[test]
    fn macos_canary_runs_or_fails_closed_when_already_seatbelt_confined_1624() {
        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(home.path()).unwrap();
        let (report, policy) = run(
            &CanaryRun {
                trigger: "test",
                scratch_parent: scratch.path(),
                daemon_pid: std::process::id(),
                home: &home_path,
                helper: None,
                allocate_private: &allocate_private,
            },
            |layout| system_policy(layout, &home_path),
            Ok,
        );
        assert!(policy.is_some());
        assert_eq!(
            std::fs::read_dir(scratch.path()).unwrap().count(),
            0,
            "cleaned up"
        );
        if crate::seatbelt::already_confined() {
            assert!(!report.ok, "{report:#?}");
            let error = report.error.as_deref().unwrap_or_default();
            assert!(
                error.contains(rsi_common::worker_fs_isolation::REASON_UNSUPPORTED)
                    && error.contains("Seatbelt"),
                "{report:#?}"
            );
            // #1654: print a visible skip marker when already confined instead of silently passing.
            crate::seatbelt::emit_seatbelt_skip(
                "macos_canary_runs_or_fails_closed_when_already_seatbelt_confined_1624",
                "already confined",
            );
            return;
        }
        assert!(report.ok, "{report:#?}");
        assert_eq!(
            report
                .cases
                .iter()
                .map(|case| case.name.as_str())
                .collect::<Vec<_>>(),
            CASES
                .iter()
                .chain(PRIVATE_CASES)
                .copied()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn macos_canary_leaking_policy_is_red_when_unconfined_1624() {
        if crate::seatbelt::already_confined() {
            crate::seatbelt::emit_seatbelt_skip(
                "macos_canary_leaking_policy_is_red_when_unconfined_1624",
                "already confined",
            );
            return;
        }
        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(home.path()).unwrap();
        let (report, _) = run(
            &CanaryRun {
                trigger: "test",
                scratch_parent: scratch.path(),
                daemon_pid: std::process::id(),
                home: &home_path,
                helper: None,
                allocate_private: &allocate_private,
            },
            |layout| {
                let mut policy = system_policy(layout, &home_path);
                policy.grants.push(FsGrant {
                    path: layout.outside.clone(),
                    access: FsAccess::Rw,
                    source: "leak".into(),
                });
                policy
            },
            Ok,
        );
        assert!(!report.ok);
        let red: Vec<_> = report
            .cases
            .iter()
            .filter(|case| !case.ok)
            .map(|case| case.name.as_str())
            .collect();
        assert!(red.contains(&"outside_read"), "{red:?}");
        assert!(red.contains(&"outside_truncate"), "{red:?}");
    }

    #[test]
    fn macos_private_clone_allocation_failure_is_a_red_probe_1624() {
        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(home.path()).unwrap();
        let (report, _) = run(
            &CanaryRun {
                trigger: "test",
                scratch_parent: scratch.path(),
                daemon_pid: std::process::id(),
                home: &home_path,
                helper: None,
                allocate_private: &|_, _, _, _| Err("no private allocator".into()),
            },
            |layout| system_policy(layout, &home_path),
            Ok,
        );
        assert!(!report.ok);
        assert_eq!(
            report.error.as_deref(),
            Some("canary setup: private clone: no private allocator")
        );
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn macos_stand_in_second_socket_bind_failure_cleans_first_without_spawning_1626() {
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let scratch = short_scratch();
        let first = scratch.path().join("first.sock");
        let existing = scratch.path().join("existing.sock");
        std::fs::write(&existing, "pre-existing").unwrap();

        let spawned = AtomicUsize::new(0);
        let err = match MacStandIns::bind_paths_with(
            &[first.clone(), existing.clone()],
            |path, listener, stop_flag| {
                spawned.fetch_add(1, Ordering::SeqCst);
                std::thread::Builder::new()
                    .name("rsi-canary-standin-test".into())
                    .spawn(move || MacStandIns::serve_listener(listener, &stop_flag))
                    .map_err(|error| format!("stand-in socket {}: {error}", path.display()))
            },
        ) {
            Ok(_) => panic!("second-socket bind conflict must fail"),
            Err(error) => error,
        };
        assert!(err.contains("existing.sock"), "{err}");
        assert_eq!(
            spawned.load(Ordering::SeqCst),
            0,
            "no listener thread may spawn when a socket bind fails"
        );
        assert!(
            !first.exists(),
            "first bound socket must be removed on second-socket failure"
        );
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "pre-existing",
            "pre-existing conflicting path must stay untouched"
        );
        assert!(UnixStream::connect(&first).is_err());

        let missing_parent = scratch.path().join("absent-dir").join("second.sock");
        let err = match MacStandIns::bind_paths(&[first.clone(), missing_parent]) {
            Ok(_) => panic!("missing parent directory bind must fail"),
            Err(error) => error,
        };
        assert!(err.contains("second.sock"), "{err}");
        assert!(!first.exists());
        let rebound = UnixListener::bind(&first).expect("first socket path must be free");
        drop(rebound);
    }

    #[test]
    fn macos_stand_in_second_spawn_failure_drops_guard_and_joins_first_thread_1626() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let scratch = short_scratch();
        let first = scratch.path().join("first.sock");
        let second = scratch.path().join("second.sock");
        let first_exited = Arc::new(AtomicBool::new(false));
        let mut index = 0usize;

        let err = match MacStandIns::bind_paths_with(
            &[first.clone(), second.clone()],
            |_path, listener, stop_flag| {
                index += 1;
                if index == 1 {
                    let exited = Arc::clone(&first_exited);
                    return std::thread::Builder::new()
                        .name("rsi-canary-standin-test".into())
                        .spawn(move || {
                            MacStandIns::serve_listener(listener, &stop_flag);
                            exited.store(true, Ordering::SeqCst);
                        })
                        .map_err(|error| error.to_string());
                }
                Err("injected second listener spawn failure".into())
            },
        ) {
            Ok(_) => panic!("injected second spawn failure must fail"),
            Err(error) => error,
        };
        assert_eq!(err, "injected second listener spawn failure");
        assert!(
            first_exited.load(Ordering::SeqCst),
            "MacStandIns::drop must stop and join the first listener thread before returning"
        );
    }

    // #1645: verify the #1613-mirrored developer_git resolver enforces trusted trees, ownership, and non-writable permissions.
    #[test]
    fn developer_git_resolves_selected_and_fallback_dirs_without_trampoline_1645() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let chmod = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let make_tree = |tree_root: &Path, git_mode: u32| -> PathBuf {
            let usr = tree_root.join("usr");
            let bin = usr.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            for dir in [tree_root, &usr, &bin] {
                chmod(dir, 0o755);
            }
            let git = bin.join("git");
            std::fs::write(&git, "#!/bin/sh\n").unwrap();
            chmod(&git, git_mode);
            git
        };

        let scratch = short_scratch();
        let root = std::fs::canonicalize(scratch.path()).unwrap();
        let euid = std::fs::symlink_metadata(&root).unwrap().uid();
        let custom = PathBuf::from("/opt/custom/bin/git");
        assert_eq!(developer_git(custom.clone()), custom);

        let selected_dir = root.join("selected-dev");
        let first_dir = root.join("xcode-dev");
        let second_dir = root.join("clt-dev");
        let selected_git = make_tree(&selected_dir, 0o644);
        let first_git = make_tree(&first_dir, 0o755);
        let second_git = make_tree(&second_dir, 0o755);
        let trusted = vec![selected_dir.clone(), first_dir.clone(), second_dir.clone()];

        let select_link = root.join("xcode_select_link");
        symlink(&selected_dir, &select_link).unwrap();
        assert_eq!(
            developer_git_in(
                &select_link,
                &[first_dir.as_path(), second_dir.as_path()],
                &trusted,
                Some(euid),
            ),
            Some(first_git.clone()),
            "non-executable git in select_link must be skipped for fallback"
        );

        chmod(&selected_git, 0o755);
        assert_eq!(
            developer_git_in(
                &select_link,
                &[first_dir.as_path(), second_dir.as_path()],
                &trusted,
                Some(euid),
            ),
            Some(selected_git.clone()),
            "executable git in select_link must take precedence"
        );

        let missing_link = root.join("missing_select_link");
        assert_eq!(
            developer_git_in(
                &missing_link,
                &[first_dir.as_path(), second_dir.as_path()],
                &trusted,
                Some(euid),
            ),
            Some(first_git.clone()),
            "missing select_link must fall back to first developer dir"
        );

        std::fs::remove_file(&first_git).unwrap();
        assert_eq!(
            developer_git_in(
                &missing_link,
                &[first_dir.as_path(), second_dir.as_path()],
                &trusted,
                Some(euid),
            ),
            Some(second_git.clone()),
            "absent first developer dir must fall back to second developer dir"
        );

        let empty_dir = root.join("empty-dev");
        std::fs::create_dir_all(&empty_dir).unwrap();
        chmod(&empty_dir, 0o755);
        assert_eq!(
            developer_git_in(
                &missing_link,
                &[empty_dir.as_path()],
                std::slice::from_ref(&empty_dir),
                Some(euid),
            ),
            None
        );

        // #1645: reject select_link or symlink targets that escape trusted_trees.
        let outside_dir = root.join("outside-dev");
        let outside_git = make_tree(&outside_dir, 0o755);
        let escape_select = root.join("escape_select_link");
        symlink(&outside_dir, &escape_select).unwrap();
        assert_eq!(
            developer_git_in(&escape_select, &[], &trusted, Some(euid)),
            None,
            "select_link escaping trusted_trees must be rejected"
        );
        assert_eq!(
            developer_git_in(
                &escape_select,
                &[second_dir.as_path()],
                &trusted,
                Some(euid),
            ),
            Some(second_git.clone()),
            "escaped select_link must be skipped for trusted fallback"
        );
        let symlink_tree = root.join("symlink-tree");
        let symlink_bin = symlink_tree.join("usr/bin");
        std::fs::create_dir_all(&symlink_bin).unwrap();
        for dir in [&symlink_tree, &symlink_tree.join("usr"), &symlink_bin] {
            chmod(dir, 0o755);
        }
        symlink(&outside_git, symlink_bin.join("git")).unwrap();
        assert_eq!(
            developer_git_in(
                &missing_link,
                &[symlink_tree.as_path()],
                std::slice::from_ref(&symlink_tree),
                Some(euid),
            ),
            None,
            "symlinked git escaping trusted_trees must be rejected"
        );

        // #1645: reject group-writable (0o775) or world-writable (0o777) executables and 0o777 ancestor directories.
        for bad_mode in [0o775, 0o777] {
            chmod(&selected_git, bad_mode);
            assert_eq!(
                developer_git_in(&select_link, &[], &trusted, Some(euid)),
                None,
                "mode {bad_mode:#o} executable must be rejected"
            );
        }
        chmod(&selected_git, 0o755);
        let selected_bin = selected_dir.join("usr/bin");
        chmod(&selected_bin, 0o777);
        assert_eq!(
            developer_git_in(&select_link, &[], &trusted, Some(euid)),
            None,
            "0o777 ancestor directory must be rejected"
        );
        chmod(&selected_bin, 0o755);
        chmod(&selected_dir, 0o777);
        assert_eq!(
            developer_git_in(&select_link, &[], &trusted, Some(euid)),
            None,
            "0o777 trusted tree root must be rejected"
        );
        chmod(&selected_dir, 0o755);

        // #1645: reject candidates whose owner does not match required_uid.
        assert_eq!(
            developer_git_in(
                &select_link,
                &[second_dir.as_path()],
                &trusted,
                Some(euid.saturating_add(1)),
            ),
            None,
            "mismatched required_uid must be rejected"
        );

        // #1645: macos_canary_path must never prepend an untrusted directory to PATH.
        assert_eq!(
            macos_canary_path(&selected_git),
            std::ffi::OsStr::new("/usr/local/bin:/usr/bin:/bin")
        );

        let host_git = developer_git(PathBuf::from("/usr/bin/git"));
        let host_trusted = macos_trusted_trees();
        let trusted_host_git_exists = [
            "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
            "/Library/Developer/CommandLineTools/usr/bin/git",
        ]
        .iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .any(|real| is_trusted_git_candidate(&real, &host_trusted, Some(0)));
        if trusted_host_git_exists {
            assert_ne!(host_git, Path::new("/usr/bin/git"));
            assert!(host_git.ends_with("usr/bin/git"), "{}", host_git.display());
            assert!(
                host_trusted.iter().any(|tree| host_git.starts_with(tree)),
                "host git {} must lie under a trusted tree",
                host_git.display()
            );
        }
    }

    // #1645: verify macOS canary git resolution and payload commands name the developer-directory git instead of /usr/bin/git.
    #[test]
    fn macos_canary_commands_name_resolved_developer_git_1645() {
        let git = macos_git_program();
        assert_eq!(git, developer_git(PathBuf::from("/usr/bin/git")));
        assert!(git.is_absolute(), "{}", git.display());
        let host_trusted = macos_trusted_trees();
        let developer_dir_present = std::fs::canonicalize("/var/db/xcode_select_link")
            .into_iter()
            .chain(
                [
                    "/Applications/Xcode.app/Contents/Developer",
                    "/Library/Developer/CommandLineTools",
                ]
                .map(PathBuf::from),
            )
            .map(|dir| dir.join("usr/bin/git"))
            .filter_map(|candidate| std::fs::canonicalize(candidate).ok())
            .any(|real| is_trusted_git_candidate(&real, &host_trusted, Some(0)));
        if developer_dir_present {
            assert_ne!(git, Path::new("/usr/bin/git"));
            assert!(
                host_trusted.iter().any(|tree| git.starts_with(tree)),
                "unexpected macOS canary git path: {}",
                git.display()
            );
            assert!(git.ends_with("usr/bin/git"), "{}", git.display());
        }

        assert_eq!(
            macos_canary_path(Path::new("/usr/bin/git")),
            std::ffi::OsStr::new("/usr/local/bin:/usr/bin:/bin")
        );
        let expected_path = macos_canary_path(&git);
        if developer_dir_present {
            let expected_prefix = format!("{}:", git.parent().unwrap().display());
            assert!(
                expected_path
                    .to_string_lossy()
                    .starts_with(&expected_prefix),
                "{expected_path:?}"
            );
        }

        assert!(
            !MACOS_SCRIPT.contains(" git ") && !MACOS_SCRIPT.contains("'git "),
            "{MACOS_SCRIPT}"
        );
        assert!(
            !MACOS_PRIVATE_SCRIPT.contains(" git ") && !MACOS_PRIVATE_SCRIPT.contains("'git "),
            "{MACOS_PRIVATE_SCRIPT}"
        );

        let scratch = short_scratch();
        let home = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(home.path()).unwrap();
        let layout = setup(&scratch.path().join("c"), &home_path).unwrap();
        let canary = CanaryRun {
            trigger: "test",
            scratch_parent: scratch.path(),
            daemon_pid: std::process::id(),
            home: &home_path,
            helper: None,
            allocate_private: &allocate_private,
        };
        let private = setup_private(&layout, &canary).unwrap();
        let fence = crate::seatbelt::SeatbeltFence::from_policy(
            &system_policy(&layout, &home_path),
            &crate::sbpl::Protected::default(),
        )
        .unwrap();

        let payload = configure_macos_payload(fence.command("/bin/sh"), &canary, &layout, &git);
        let args: Vec<_> = payload.get_args().collect();
        assert_eq!(args.last().copied(), Some(git.as_os_str()), "{args:?}");
        let path_env = payload
            .get_envs()
            .find_map(|(k, v)| (k == "PATH").then_some(v.unwrap()))
            .expect("PATH must be set on macOS canary payload");
        assert_eq!(path_env, expected_path.as_os_str());

        let private_payload =
            configure_macos_private_payload(fence.command("/bin/sh"), &canary, &private, &git);
        let private_args: Vec<_> = private_payload.get_args().collect();
        assert_eq!(
            private_args.last().copied(),
            Some(git.as_os_str()),
            "{private_args:?}"
        );
        let private_path_env = private_payload
            .get_envs()
            .find_map(|(k, v)| (k == "PATH").then_some(v.unwrap()))
            .expect("PATH must be set on macOS private canary payload");
        assert_eq!(private_path_env, expected_path.as_os_str());
    }

    // #1646: verify macos_trusted_developer_git_dir returns None or a parent dir whose git passes the trust check.
    #[test]
    fn macos_trusted_developer_git_dir_is_none_or_trusted_1646() {
        let trusted_trees = macos_trusted_trees();
        if let Some(dir) = macos_trusted_developer_git_dir() {
            assert!(dir.is_absolute(), "{}", dir.display());
            assert_ne!(dir, Path::new("/usr/bin"));
            let git = std::fs::canonicalize(dir.join("git"))
                .expect("trusted developer git dir must contain git");
            assert!(
                is_trusted_git_candidate(&git, &trusted_trees, Some(0)),
                "returned git {} must pass developer-tree trust check",
                git.display()
            );
            assert_eq!(macos_git_program(), git);
        } else {
            assert_eq!(macos_git_program(), Path::new("/usr/bin/git"));
        }
    }
}
