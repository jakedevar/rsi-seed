//! Private-layout sandbox allocation (#6635 S2, #7172): a snapshot for
//! the confined daemon, a shared clone for other callers. The layout types and the hardening
//! of daemon git are in `rsid_core::sandbox_git` (re-exported here); ingest and
//! reclaim are in `rsid-ops`.

use super::{
    ProcessLimits, allocation_git_timeout, capture_bounded_with_limits, git_command, run_git_text,
};
use crate::error::{DaemonError, Result};
pub use rsid_core::sandbox_git::*;
use std::path::Path;

/// One hardened git command in `cwd`, bounded like the worktree allocation:
/// its trimmed stdout, or why it failed with git's own message. `alternates`
/// names one more object directory the command may read (never write).
fn git_run(cwd: &Path, alternates: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut command = git_command();
    command.current_dir(cwd).args(args);
    if let Some(objects) = alternates {
        command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects);
    }
    harden_command(&mut command);
    let limits = ProcessLimits {
        execution_timeout: allocation_git_timeout(),
        ..ProcessLimits::default()
    };
    let output = capture_bounded_with_limits(&mut command, "private sandbox", None, limits)?;
    // The subcommand, past any leading `-c key=value` options.
    let mut words = args.iter().copied();
    let step = loop {
        match words.next() {
            Some("-c") => drop(words.next()),
            other => break other.unwrap_or_default(),
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(DaemonError::Process(format!(
            "`git {step}` failed: {}",
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// One hardened git step in `cwd`, bounded like the worktree allocation.
fn git_in(cwd: &Path, args: &[&str]) -> Result<()> {
    git_run(cwd, None, args).map(drop)
}

// #8373: the `thoughts/` paths the commit's Rust sources name, which a compile may read (`include_str!`).
fn compile_time_thoughts_keep(root: &Path, commit: &str) -> Result<Vec<String>> {
    let mut command = git_command();
    command.current_dir(root).args([
        "grep",
        "-hoE",
        "-e",
        THOUGHTS_PATH_GREP_PATTERN,
        commit,
        "--",
        "*.rs",
    ]);
    harden_command(&mut command);
    let limits = ProcessLimits {
        execution_timeout: allocation_git_timeout(),
        ..ProcessLimits::default()
    };
    let output = capture_bounded_with_limits(&mut command, "private sandbox", None, limits)?;
    match output.status.code() {
        Some(0 | 1) => Ok(compile_time_thoughts_paths(&String::from_utf8_lossy(
            &output.stdout,
        ))),
        _ => Err(DaemonError::Process(format!(
            "`git grep` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// The typed refusal of a hub ingest whose hub is not the custody's canonical
/// repository, or whose object-store chain names any other store (#7445).
pub const PUBLISH_HUB_NOT_CANONICAL: &str = "publish_hub_not_canonical";

/// Hub #7445: the one proof every ingest into a hub makes before any git runs
/// there. The hub is read from the sandbox's worker-writable alternates, so a
/// worker can build a fake hub holding a loose `refs/seed/sources/<id>` (and
/// alternates naming a sibling's store). Accepted only when the hub is the
/// custody's `canonical_repo` and the store chain is exactly sandbox -> that
/// hub, with no further alternates ([`super::pinned_remote::refuse_foreign_alternates_of`]).
/// Returns the canonical hub path.
///
/// Since #7263 the sandbox's store is read only by the fenced pack, so a
/// sibling's objects named through the chain are unreadable there anyway. The
/// hub comparison is still the only thing that keeps the daemon from making
/// its scratch in, running git in, fetching into and returning a worker-built
/// repository; the chain check gives the typed early refusal, and it is the
/// barrier where no Landlock fence exists and the pack runs unfenced.
///
/// # Errors
/// [`PUBLISH_HUB_NOT_CANONICAL`], naming the hub and why.
fn refuse_untrusted_hub(
    root: &Path,
    hub: &Path,
    canonical_repo: &Path,
) -> Result<std::path::PathBuf> {
    let refuse = |why: String| {
        DaemonError::Process(format!(
            "{PUBLISH_HUB_NOT_CANONICAL}: private sandbox {} names the hub {}, which the \
             daemon will not fetch into: {why}",
            root.display(),
            hub.display()
        ))
    };
    let canonical = std::fs::canonicalize(canonical_repo).map_err(|error| {
        refuse(format!(
            "the canonical repository {} cannot be resolved ({error})",
            canonical_repo.display()
        ))
    })?;
    match std::fs::canonicalize(hub) {
        Ok(resolved) if resolved == canonical => {}
        _ => {
            return Err(refuse(format!(
                "it is not the canonical repository {}",
                canonical.display()
            )));
        }
    }
    super::pinned_remote::refuse_foreign_alternates_of(
        &root.join(".git").join("objects"),
        &canonical,
    )
    .map_err(refuse)?;
    Ok(canonical)
}

/// Hub #7404: the most an ingest may bring into the hub, counted over the
/// objects the hub lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngestBound {
    pub max_objects: u64,
    pub max_bytes: u64,
}

impl IngestBound {
    /// What one publication of a worker's branch may carry.
    pub const PUBLISH: Self = Self {
        max_objects: 250_000,
        max_bytes: 512 << 20,
    };
}

/// Hub #7439: every production ingest (fork, custody, topology, review
/// publication, merge queue, operator land, archive purge) carries one
/// publication's bound, [`IngestBound::PUBLISH`].
impl Default for IngestBound {
    fn default() -> Self {
        Self::PUBLISH
    }
}

/// The leading code of the error of an ingest over its [`IngestBound`].
pub const INGEST_TOO_LARGE: &str = "ingest_too_large";
/// The leading code of the error of an ingest whose objects failed git's fsck.
pub const INGEST_MALFORMED: &str = "ingest_malformed";
// #9027: neither the sandbox nor the hub holds the requested commit.
pub const INGEST_SOURCE_MISSING: &str = "ingest_source_missing";

/// Make `commit` of the private sandbox at `root` readable from its hub, where
/// every daemon fork, publication and verification of an unlanded commit reads
/// it. A linked sandbox shares the hub's object store, so this is `None` for
/// it. Returns the hub. The caller must not hold the hub's repository mutation
/// lock ([`publish_to_hub_verified_locked`] is the form for one that does).
///
/// `canonical_repo` is the repository the caller's custody names (the custody
/// row's `canonical_repo_dir`, a topology execution's `repo_root`, the session's
/// project checkout), never a path read from the sandbox.
///
/// This is the only way worker-controlled objects enter a hub (hub #7467,
/// #7439; `hub_ingest_choke_point` pins it): [`ingest_into_hub`] checks the
/// commit is a full id, the hub is `canonical_repo` and the store chain names
/// nothing else (#7445, before any git runs in the hub and again under its
/// lock), refuses a redirected git directory and a symlinked object store
/// (#7368), reads the sandbox's store only by a pack confined to the worker's
/// read set into a daemon scratch (#7263, [`fenced_ingest`]), counts the objects
/// the hub lacks against `bound` (`ingest_too_large`) and fetches from the
/// scratch with git's fsck (`ingest_malformed`, #7404), so a worker cannot
/// carry a sibling's objects, fill the hub's disk or plant a malformed or
/// hostile object (a `.git` tree entry, a crafted `.gitmodules`) in the store
/// every sandbox, fork and lander reads.
///
/// A rejected ingest keeps nothing: the fetch always runs `index-pack --strict`
/// (`fetch.unpackLimit=1`), which installs its pack only after fsck passes, so a
/// retry of the same commit is checked again instead of finding the malformed
/// objects already present. (git documents `fetch.fsckObjects` as not
/// quarantined for the loose-object `unpack-objects` path, which this never
/// takes.) The severities come from the hub's config, which the private layout
/// keeps operator-owned.
///
/// # Errors
/// [`PUBLISH_HUB_NOT_CANONICAL`] for a hub that is not `canonical_repo` or a
/// store chain naming another store; [`INGEST_TOO_LARGE`]; [`INGEST_MALFORMED`];
/// a commit that is not a full id; a refused git directory or object store; a
/// failed pack or fetch.
pub fn publish_to_hub_verified(
    root: &Path,
    commit: &str,
    canonical_repo: &Path,
    bound: IngestBound,
) -> Result<Option<std::path::PathBuf>> {
    ingest_into_hub(root, commit, canonical_repo, bound, HubLock::Take)
}

/// [`publish_to_hub_verified`] for a caller that already holds the repository
/// mutation lock of `canonical_repo` (the archive purge proves a private root
/// and ingests its tip in one locked section). Every check is the same; both
/// hub checks run under the caller's lock.
///
/// # Errors
/// Those of [`publish_to_hub_verified`]; refused when nobody holds the lock.
pub fn publish_to_hub_verified_locked(
    root: &Path,
    commit: &str,
    canonical_repo: &Path,
    bound: IngestBound,
) -> Result<Option<std::path::PathBuf>> {
    ingest_into_hub(root, commit, canonical_repo, bound, HubLock::HeldByCaller)
}

/// Who takes the hub's repository mutation lock around an ingest.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HubLock {
    Take,
    HeldByCaller,
}

/// Whether `commit` is a full object id (sha1 or sha256 hex).
fn is_full_object_id(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Test support (hub #7439): while the returned guard lives, the ingest of the
/// sandbox at `root` is held to `bound` instead of what its caller passes, so a
/// hostile test can drive a production caller (which passes
/// [`IngestBound::default`]) over its bound with a small commit. Keyed by the
/// canonical root, so parallel tests of other sandboxes are unaffected. Never
/// compiled into a release build.
///
/// # Panics
/// `root` does not resolve.
#[cfg(any(test, feature = "test-seam"))]
#[must_use]
pub fn hold_ingest_bound_for_test(root: &Path, bound: IngestBound) -> IngestBoundForTest {
    let key = std::fs::canonicalize(root).expect("a test sandbox root resolves");
    test_bounds().push((key.clone(), bound));
    IngestBoundForTest(key)
}

/// The guard of [`hold_ingest_bound_for_test`].
#[cfg(any(test, feature = "test-seam"))]
pub struct IngestBoundForTest(std::path::PathBuf);

#[cfg(any(test, feature = "test-seam"))]
impl Drop for IngestBoundForTest {
    fn drop(&mut self) {
        test_bounds().retain(|(root, _)| *root != self.0);
    }
}

#[cfg(any(test, feature = "test-seam"))]
fn test_bounds() -> std::sync::MutexGuard<'static, Vec<(std::path::PathBuf, IngestBound)>> {
    static BOUNDS: std::sync::Mutex<Vec<(std::path::PathBuf, IngestBound)>> =
        std::sync::Mutex::new(Vec::new());
    BOUNDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The single choke point of every hub ingest; see [`publish_to_hub_verified`].
fn ingest_into_hub(
    root: &Path,
    commit: &str,
    canonical_repo: &Path,
    bound: IngestBound,
    lock: HubLock,
) -> Result<Option<std::path::PathBuf>> {
    // Hub #7456: the id goes into a refspec and a revision list below; nothing
    // but a full hex id reaches either.
    if !is_full_object_id(commit) {
        return Err(DaemonError::Process(format!(
            "ingest of {commit:?}: not a full commit id"
        )));
    }
    #[cfg(any(test, feature = "test-seam"))]
    let bound = std::fs::canonicalize(root)
        .ok()
        .and_then(|key| {
            test_bounds()
                .iter()
                .find(|(r, _)| *r == key)
                .map(|(_, b)| *b)
        })
        .unwrap_or(bound);
    let (Some(hub), Some(id)) = (hub_of_private(root), root_id(root)) else {
        return Ok(None);
    };
    // Before the hub's lock or any read of its refs: a fake hub is never
    // locked, read by git or fetched into.
    let hub = refuse_untrusted_hub(root, &hub, canonical_repo)?;
    let bad = || DaemonError::Process("private sandbox does not name a pinned hub".into());
    let refspec = format!("+{commit}:{}", ingest_ref(id));
    let locked = || {
        // The alternates file is worker-writable: the hub must hold the pin the
        // daemon wrote for exactly this sandbox before it is treated as its hub.
        let pin = super::resolve_ref_locked(&hub, &source_pin_ref(id))?.ok_or_else(bad)?;
        // Hub #7445: the alternates may have been rewritten since the check
        // above; repeat it under the lock, before the scratch and the fetch.
        // The fenced pack (#7263) is what closes the race after this point.
        refuse_untrusted_hub(root, &hub, canonical_repo)?;
        // Hub #7188 B1: a `commondir` file in the sandbox's `.git` names
        // another repository. The fenced pack never reads the sandbox's git
        // directory, but such a sandbox is refused outright.
        refuse_git_dir_redirect(&root.join(".git"))?;
        // Hub #7368: a symlinked store, fan-out directory, loose object or
        // pack is refused up front with a plain reason, before the count and
        // the pack. A point-in-time check: the fence below is what keeps a
        // symlink planted after it (or an alternates line) from carrying a
        // sibling's objects (#7263).
        refuse_symlinked_object_store(&root.join(".git")).map_err(|why| {
            DaemonError::Process(format!(
                "private sandbox object store is not its own: {why}"
            ))
        })?;
        let bases = hub_bases(&hub, id, pin)?;
        // Hub #7263: the sandbox's store is read only by fenced git from a
        // daemon scratch repository; the hub fetches from that scratch.
        let scratch = fenced_ingest::Scratch::create(root, &hub, commit)?;
        if !scratch.holds(commit)? {
            return Err(DaemonError::Process(format!(
                "{INGEST_SOURCE_MISSING}: {commit} is in neither the private sandbox nor the hub"
            )));
        }
        check_ingest_bound(&scratch, commit, &bases, bound)?;
        scratch.pack(commit, &bases)?;
        let source = scratch.path().to_str().ok_or_else(bad)?.to_owned();
        git_in(
            &hub,
            &[
                "-c",
                "fetch.fsckObjects=true",
                // Always `index-pack --strict`: it keeps the incoming pack in a
                // temporary file and installs it only after fsck passes, where
                // `unpack-objects` writes loose objects as it goes.
                "-c",
                "fetch.unpackLimit=1",
                "fetch",
                "-q",
                "--no-tags",
                &source,
                &refspec,
            ],
        )
        .map_err(|error| match error {
            DaemonError::Process(text) if text.contains("fsck error") => DaemonError::Process(
                format!("{INGEST_MALFORMED}: git's fsck rejected an object of {commit}: {text}"),
            ),
            other => other,
        })
    };
    match lock {
        HubLock::Take => super::with_repository_mutation_as(
            &hub,
            super::RepositoryHolder::Operation("private_source_ingest"),
            locked,
        )?,
        HubLock::HeldByCaller => {
            if !super::repository_mutation_is_held(&hub)? {
                return Err(DaemonError::Process(format!(
                    "a locked ingest into {} runs only under that repository's mutation lock",
                    hub.display()
                )));
            }
            locked()?;
        }
    }
    Ok(Some(hub))
}

pub mod consult;
mod fenced_ingest;
pub mod object_store;
pub(crate) mod snapshot;

/// What the hub already holds completely (hub #7404, #7263): every
/// remote-tracking ref of the hub, the pin of this sandbox's allocated source
/// (`pin`) and an earlier ingest of this sandbox; the last lets a branch grow
/// across publications. Read from the hub's refs, which are the daemon's: the
/// sandbox's own refs are worker-written (a planted `refs/remotes/x` naming the
/// commit would hide every object). Deduplicated full object ids.
fn hub_bases(hub: &Path, id: uuid::Uuid, pin: String) -> Result<Vec<String>> {
    let mut bases = vec![pin];
    if let Some(oid) = super::resolve_ref_locked(hub, &ingest_ref(id))? {
        bases.push(oid);
    }
    let mut command = git_command();
    command
        .current_dir(hub)
        .args(["for-each-ref", "--format=%(objectname)", "refs/remotes/"]);
    harden_command(&mut command);
    let limits = ProcessLimits {
        execution_timeout: allocation_git_timeout(),
        max_stdout_bytes: fenced_ingest::BASE_LIST_BYTES,
        ..ProcessLimits::default()
    };
    let output = capture_bounded_with_limits(&mut command, "hub remote refs", None, limits)?;
    if !output.status.success() {
        return Err(DaemonError::Process(format!(
            "`git for-each-ref` in the hub failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    bases.extend(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|oid| !oid.is_empty())
            .map(str::to_owned),
    );
    if let Some(odd) = bases.iter().find(|oid| !is_full_object_id(oid)) {
        return Err(DaemonError::Process(format!(
            "hub ref names {odd:?}, not a full object id"
        )));
    }
    bases.sort();
    bases.dedup();
    Ok(bases)
}

/// Refuse an ingest of `commit` that would bring more than `bound` into the hub
/// (hub #7404), before anything is fetched or packed. The objects are counted
/// over `bases` ([`hub_bases`]) by the fenced walk of the scratch (#7263), which
/// reads the sandbox's store only within the worker's read set. `commit`'s
/// closure is fixed by its id, so the count cannot change before the fetch.
fn check_ingest_bound(
    scratch: &fenced_ingest::Scratch,
    commit: &str,
    bases: &[String],
    bound: IngestBound,
) -> Result<()> {
    let too_large = |what: String| {
        DaemonError::Process(format!(
            "{INGEST_TOO_LARGE}: the ingest of {commit} would bring {what} into the hub, which lacks them; one publication may carry at most {} objects and {} bytes",
            bound.max_objects, bound.max_bytes
        ))
    };
    let objects = scratch.count(commit, bases, "--count")?;
    if objects > bound.max_objects {
        return Err(too_large(format!("{objects} objects")));
    }
    let bytes = scratch.count(commit, bases, "--disk-usage")?;
    if bytes > bound.max_bytes {
        return Err(too_large(format!("{bytes} bytes ({objects} objects)")));
    }
    Ok(())
}

/// The tracking ref a private sandbox's `git fetch origin` used to keep fresh.
pub const ORIGIN_ROLLING_TRACKING: &str = "refs/remotes/origin/rolling";

/// Hub #7188 B1: a private sandbox's `.git` holding a `commondir` or `gitdir`
/// file names another repository; the daemon runs no git there.
fn refuse_git_dir_redirect(git_dir: &Path) -> Result<()> {
    match git_dir_redirect(git_dir) {
        Some(file) => Err(DaemonError::Process(format!(
            "private sandbox git directory {} holds a `{file}` file naming another repository",
            git_dir.display()
        ))),
        None => Ok(()),
    }
}

/// One hardened git command against the private sandbox's own git directory,
/// named by `GIT_DIR` (never found by discovery from the worker-writable root,
/// hub #7188 F6), bounded like the allocation's. Returns the raw output.
fn git_in_sandbox_dir(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut command = git_command();
    command
        .current_dir(root)
        .env("GIT_DIR", root.join(".git"))
        // Hub #7188 B1: defence in depth only; git still reads refs through a
        // `commondir` file (review #7359), so callers refuse one first.
        .env("GIT_COMMON_DIR", root.join(".git"))
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args);
    harden_command(&mut command);
    let limits = ProcessLimits {
        execution_timeout: allocation_git_timeout(),
        ..ProcessLimits::default()
    };
    capture_bounded_with_limits(&mut command, "private sandbox ref", None, limits)
}

/// Hub #7188 F8: under `worker_fs_isolation = enforce` a worker holds no push
/// key and no ssh agent, so its own `git fetch origin` fails and its
/// `refs/remotes/origin/rolling` would never move again. The daemon keeps it
/// fresh instead: it copies the hub's own tracking ref (which the daemon's
/// fetches keep current through the pinned remote) into the private sandbox
/// at `root`, never fetching from the network and never reading a ref the
/// worker wrote.
///
/// Runs only while no process of the sandbox's provider runs (allocation and
/// the launch before the fence goes up), because the sandbox's git directory is
/// worker-writable: the ref's parent directories are checked not to be
/// symlinks first, so the write cannot be redirected out of the sandbox, and a
/// concurrent worker is the one race this cannot close. The ref only moves
/// forward (the hub tip must descend from the sandbox's current value); a
/// linked sandbox shares the hub's refs and a root whose alternates or hub pin
/// do not authenticate is left alone. Returns the commit it set, `None` when
/// nothing changed.
///
/// # Errors
/// The sandbox's git directory is not a real directory with plain ref paths
/// and no `commondir` or `gitdir` file (hub #7188 B1),
/// or a git command failed.
pub fn refresh_origin_rolling(root: &Path) -> Result<Option<String>> {
    // #9525: the caller is the provider launch, after the daemon's scope for
    // this turn has ended; a daemon that confines its git runs this inside
    // the domain it keeps for this sandbox.
    super::in_daemon_git_sandbox_scope(root, |origin| refresh_origin_rolling_in_scope(root, origin))
        .unwrap_or(Ok(None))
}

fn refresh_origin_rolling_in_scope(root: &Path, origin: Option<&Path>) -> Result<Option<String>> {
    if layout_of(root) != Some(SandboxLayout::Private) {
        return Ok(None);
    }
    let git_dir = root.join(".git");
    refuse_git_dir_redirect(&git_dir)?;
    let hub = if let Some(origin) = origin {
        if !snapshot::proves_origin(
            root,
            &super::repository_identity_path(origin)?.join("objects"),
        ) {
            return Ok(None);
        }
        origin.to_path_buf()
    } else {
        // A legacy alternate is worker-writable. Require its hub's pin.
        let (Some(hub), Some(id)) = (hub_of_private(root), root_id(root)) else {
            return Ok(None);
        };
        if run_git_text(
            &hub,
            &["rev-parse", "--verify", "-q", &source_pin_ref(id)],
            "hub source pin",
        )
        .is_err()
        {
            return Ok(None);
        }
        hub
    };
    let Ok(tip) = run_git_text(
        &hub,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{ORIGIN_ROLLING_TRACKING}^{{commit}}"),
        ],
        "hub origin/rolling",
    ) else {
        return Ok(None);
    };
    let tip = tip.trim().to_owned();
    // Every directory the ref write walks must be the sandbox's own: a worker
    // that made one a symlink would redirect the write.
    let mut path = git_dir.clone();
    for part in ["refs", "remotes", "origin"] {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(DaemonError::Process(format!(
                    "private sandbox ref path {} is not a plain directory",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(DaemonError::Process(error.to_string())),
        }
    }
    for leaf in ["rolling", "rolling.lock"] {
        let leaf = git_dir.join("refs/remotes/origin").join(leaf);
        if std::fs::symlink_metadata(&leaf).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(DaemonError::Process(format!(
                "private sandbox ref path {} is a symlink",
                leaf.display()
            )));
        }
    }
    // Hub #7368: the write also appends the ref's reflog under `logs/`; a
    // symlinked `logs` component would redirect that write out of the sandbox.
    refuse_symlinked_components(&git_dir, "logs/refs/remotes/origin/rolling")
        .map_err(|why| DaemonError::Process(format!("private sandbox reflog path: {why}")))?;
    let current = git_in_sandbox_dir(
        root,
        &[
            "rev-parse",
            "--verify",
            "-q",
            "--end-of-options",
            &format!("{ORIGIN_ROLLING_TRACKING}^{{commit}}"),
        ],
    )?;
    let current = current
        .status
        .success()
        .then(|| String::from_utf8_lossy(&current.stdout).trim().to_owned());
    if current.as_deref() == Some(tip.as_str()) {
        return Ok(None);
    }
    if let Some(origin) = origin.filter(|_| snapshot::is_snapshot(root)) {
        snapshot::import_tip(root, origin, &tip, current.as_deref())?;
    }
    if let Some(current) = &current {
        // Forward only: a sandbox already ahead of the hub's ref keeps its value.
        let ancestor = git_in_sandbox_dir(root, &["merge-base", "--is-ancestor", current, &tip])?;
        if !ancestor.status.success() {
            return Ok(None);
        }
    }
    // Again just before the one write: the reads above may have taken a while.
    refuse_git_dir_redirect(&git_dir)?;
    let update = git_in_sandbox_dir(root, &["update-ref", ORIGIN_ROLLING_TRACKING, &tip])?;
    if !update.status.success() {
        return Err(DaemonError::Process(format!(
            "`git update-ref` of {ORIGIN_ROLLING_TRACKING} failed: {}",
            String::from_utf8_lossy(&update.stderr).trim()
        )));
    }
    Ok(Some(tip))
}

/// Carry the hub's hook path and remote URL into the new clone, so worker git
/// still runs the repository hooks and names the project's remote as `origin`,
/// as in a linked sandbox. The daemon never reads either (its git is hardened).
fn inherit_hub_config(hub: &Path, root: &Path) -> Result<()> {
    for key in ["core.hooksPath", "remote.origin.url"] {
        if let Ok(value) = run_git_text(hub, &["config", "--local", "--get", key], "hub config") {
            git_in(root, &["config", "--local", key, &value])?;
        }
    }
    Ok(())
}

fn populate(root: &Path, commit: &str, scope: SandboxTreeScope) -> Result<()> {
    if scope == SandboxTreeScope::WithoutThoughts {
        let keep = compile_time_thoughts_keep(root, commit)?;
        write_without_thoughts_patterns(root, &keep)
            .map_err(|error| DaemonError::Process(error.to_string()))?;
        git_in(root, &["config", "--local", "core.sparseCheckout", "true"])?;
    }
    git_in(root, &["read-tree", "--reset", "-u", "HEAD"])
}

/// The caller holds the repository mutation lock. A daemon with the git hook
/// always takes the read-only donor path, including in the fence canary.
/// Other consumers retain their shared clone and source pin for publication.
pub fn allocate_private_locked(
    origin: &Path,
    root: &Path,
    branch: &str,
    commit: &str,
    scope: SandboxTreeScope,
) -> Result<()> {
    if super::daemon_git_hook_installed() {
        return snapshot::allocate(origin, root, branch, commit, scope);
    }
    let bad = || DaemonError::InvalidParam("sandbox root is not a UUID-named UTF-8 path".into());
    let pin = source_pin_ref(root_id(root).ok_or_else(bad)?);
    let root_text = root.to_str().ok_or_else(bad)?;
    let origin_text = origin.to_str().ok_or_else(bad)?;
    let reference = format!("refs/heads/{branch}");
    // Create-only: an existing pin belongs to another allocation.
    let zero = "0".repeat(commit.len());
    git_in(origin, &["update-ref", &pin, commit, &zero])?;
    let built = (|| {
        // `-s` shares the hub's objects through alternates; the remote is `origin`.
        git_in(origin, &["clone", "-sqn", "--", origin_text, root_text])?;
        inherit_hub_config(origin, root)?;
        // The clone checked out the hub's branch name: move HEAD to the sandbox
        // branch at the source, populate the tree from it, drop the inherited one.
        let inherited = run_git_text(root, &["symbolic-ref", "-q", "HEAD"], "read clone HEAD")?;
        git_in(root, &["update-ref", &reference, commit])?;
        git_in(root, &["symbolic-ref", "HEAD", &reference])?;
        populate(root, commit, scope)?;
        if inherited != reference {
            git_in(root, &["update-ref", "-d", &inherited])?;
        }
        // Hub #7188 F8: start from the hub's `origin/rolling`, not the hub's local
        // branch the clone copied; best effort, the launch refreshes it again.
        let _ = refresh_origin_rolling(root);
        Ok(())
    })();
    if built.is_err() {
        let _ = std::fs::remove_dir_all(root);
        let _ = git_in(origin, &["update-ref", "-d", &pin]);
    }
    built
}

#[cfg(test)]
#[path = "../private_layout_tests.rs"]
mod tests;
