//! Hub #6277: the daemon-private git directory every daemon remote git
//! command (`ls-remote`, `fetch`) whose repository is a checkout runs in,
//! instead of the checkout itself.
//!
//! A sandbox is a linked worktree of its project's repository, so it can write
//! the repository's shared `.git/config` (and any file that config includes).
//! #6208 pins where `origin` points; #6274 stops the queue-private clone from
//! copying transport settings out of that file. A remote command run in the
//! checkout itself still read every key there: `core.sshCommand`,
//! `core.gitProxy`, `credential.helper` (and its URL-scoped forms),
//! `http.proxy`, `http.sslCAInfo`, `remote.origin.uploadpack`,
//! `remote.origin.proxy` (the [`SANDBOX_TRANSPORT_KEYS`]), `url.*.insteadOf`
//! and the origin URL itself, so a sandbox could redirect the daemon's fetch or
//! run a program with it.
//!
//! [`PrivateRemote`] removes that file from the command instead of fencing keys
//! in it one by one. `-c` overrides cannot neutralise every form a key takes:
//! a URL-scoped `http.<url>.proxy` or `credential.<url>.helper` outranks a
//! command-line `http.proxy`, and `core.gitProxy` takes its first match, which
//! is the repository's. The command runs with `GIT_DIR` set to a fresh
//! directory the daemon writes, whose `config` holds only the `origin` URLs the
//! caller verified against the daemon's pin (`rsid-store`'s `origin_pin` and
//! `PinnedRemote`, which wraps this) and fixed safety settings, and with
//! `GIT_OBJECT_DIRECTORY` set to the repository's own object store, so fetched
//! objects land where every reader looks. Git then reads exactly that
//! `config`, the daemon user's global and system config and the daemon's
//! environment: a key a sandbox writes into the shared config has no effect on
//! the command at all, whenever it is written. The fetched
//! `refs/remotes/origin/*` are copied into the repository afterwards
//! ([`PrivateRemote::publish`]) by a local `update-ref`, which runs no
//! transport and no hook.
//!
//! This crate spawns nothing itself: every git it needs runs through the
//! caller's [`GitRunner`] (the store's bounded git), so the process policy and
//! the model-control registration stay with that caller.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The transport settings of a repository's shared config that a sandbox can
/// write and that redirect a fetch or run a program during it (hub #6274's
/// list, which the queue clone refuses by name). A [`PrivateRemote`] command
/// reads none of them from the repository.
pub const SANDBOX_TRANSPORT_KEYS: &[&str] = &[
    "core.sshCommand",
    "core.gitProxy",
    "credential.helper",
    "http.proxy",
    "http.sslCAInfo",
    "remote.origin.uploadpack",
    "remote.origin.proxy",
];

/// The typed refusal of an object store whose `objects/info/alternates` the
/// daemon did not write (hub #7187, F1).
pub const OBJECTS_ALTERNATES_UNTRUSTED: &str = "objects_alternates_untrusted";

/// The files of `objects/info` that name further object stores for git.
const ALTERNATES_FILES: &[&str] = &["alternates", "http-alternates"];

/// Refuse a daemon push or fetch that would read `objects`, a repository's
/// shared object store, while a file there names another object store.
///
/// The shared objects directory is a worker write root (`rsi-worker-fence`
/// `git_roots`), and git follows `objects/info/alternates` of the directory
/// `GIT_OBJECT_DIRECTORY` names (and, recursively, of every store that file
/// names), so a worker-written file would let the unfenced daemon read, and a
/// push carry, objects from stores the fence hides from the worker. The daemon
/// never writes an alternates file into a repository's own shared store; a
/// private sandbox is the one exception: its own store names its hub, accepted
/// only when [`rsid_core::sandbox_git::private_sandbox_hub_objects`] proves the
/// hub holds the pin the daemon wrote for that sandbox, and the hub's store is
/// then checked with no exception. Any other file that names a store is foreign.
/// A file with only blank or `#`
/// comment lines names nothing and is allowed. A symlinked `objects` or `info`
/// directory or alternates file is refused without being read (#7368).
///
/// # Errors
/// [`OBJECTS_ALTERNATES_UNTRUSTED`], naming the file; the operator removes it.
pub fn refuse_foreign_alternates(objects: &Path) -> Result<(), String> {
    check_store(objects, PrivateHub::Proven)
}

/// [`refuse_foreign_alternates`] where the caller knows the project's canonical
/// repository (the custody row's `canonical_repo`): a private sandbox's store
/// may name only `<canonical_repo>/.git/objects`, so a worker-built fake hub
/// holding a loose `refs/seed/sources/<id>` is refused here too instead of
/// being trusted for the pin's presence alone (#7394).
///
/// # Errors
/// As [`refuse_foreign_alternates`].
pub fn refuse_foreign_alternates_of(objects: &Path, canonical_repo: &Path) -> Result<(), String> {
    check_store(objects, PrivateHub::Canonical(canonical_repo))
}

/// Which hub a private sandbox's own store may name.
#[derive(Clone, Copy)]
enum PrivateHub<'a> {
    /// None: any store named is foreign (a hub's own store ends the chain).
    Refused,
    /// One that holds the daemon's source pin for the sandbox
    /// ([`rsid_core::sandbox_git::private_sandbox_hub_objects`]).
    Proven,
    /// [`Self::Proven`], and the hub is this canonical repository.
    Canonical(&'a Path),
}

/// The largest alternates file read (git's own are one line).
const ALTERNATES_CAP: u64 = 64 * 1024;

/// [`refuse_foreign_alternates`] for one store. `private_hub` lets a private
/// sandbox's own store name its hub (and nothing else); the hub's store is
/// then checked with it off, so the chain ends there (review of #7187,
/// finding 1: a private sandbox's `.git/objects/info/alternates` names the hub
/// by design).
fn check_store(objects: &Path, private_hub: PrivateHub<'_>) -> Result<(), String> {
    let refuse = |what: &Path, why: &str| {
        format!(
            "{OBJECTS_ALTERNATES_UNTRUSTED}: {} {why}; the daemon writes an alternates file only \
             into a private sandbox, naming its hub, and any sandbox can write one anywhere it \
             can write, so it will not push from or fetch into this store until the operator \
             removes the file",
            what.display()
        )
    };
    // Hub #7368: `objects` itself too, or `objects/info` resolves through a
    // symlink into another repository's store (and its alternates).
    match std::fs::symlink_metadata(objects) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(refuse(objects, "is not a plain directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(refuse(objects, &format!("cannot be read ({error})"))),
    }
    let info = objects.join("info");
    match std::fs::symlink_metadata(&info) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(refuse(&info, "is not a plain directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(refuse(&info, &format!("cannot be read ({error})"))),
    }
    for name in ALTERNATES_FILES {
        let path = info.join(name);
        // Hub #7394: one bounded, non-blocking, no-follow open: a symlink,
        // FIFO or device swapped in after an `lstat` can neither redirect,
        // block nor stream the read.
        let text = match rsid_core::bounded_read::read_text_bounded_nofollow(&path, ALTERNATES_CAP)
        {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                return Err(refuse(&path, "is not a small regular file"));
            }
            Err(error) => return Err(refuse(&path, &format!("cannot be read ({error})"))),
        };
        let named: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        if named.is_empty() {
            continue;
        }
        let allowed = !matches!(private_hub, PrivateHub::Refused);
        let hub = (allowed && *name == "alternates" && named.len() == 1)
            .then(|| {
                objects
                    .parent()
                    .and_then(rsid_core::sandbox_git::private_sandbox_hub_objects)
            })
            .flatten()
            .filter(|hub| {
                Path::new(named[0]).is_absolute()
                    && std::fs::canonicalize(named[0]).is_ok_and(|named| named == *hub)
            })
            .filter(|hub| match private_hub {
                PrivateHub::Canonical(canonical) => {
                    std::fs::canonicalize(canonical.join(".git").join("objects"))
                        .is_ok_and(|canonical| canonical == *hub)
                }
                PrivateHub::Proven | PrivateHub::Refused => true,
            });
        match hub {
            Some(hub) => check_store(&hub, PrivateHub::Refused)?,
            None => return Err(refuse(&path, "names another object store")),
        }
    }
    Ok(())
}

/// The namespace a private fetch writes and [`PrivateRemote::publish`] copies.
const TRACKING_PREFIX: &str = "refs/remotes/origin/";

/// The shared symbolic default-branch ref; never copied (settlement owns it).
const TRACKING_HEAD: &str = "refs/remotes/origin/HEAD";

/// Environment a private command never inherits: each would aim git at another
/// repository, object store or config.
const CLEARED_ENV: &[&str] = &[
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_SHALLOW_FILE",
];

/// How a [`PrivateRemote`] runs its local git commands: the caller's command
/// constructor and bounded runner.
pub trait GitRunner {
    /// A git command under the caller's environment policy, not yet aimed.
    fn git(&self) -> Command;
    /// Run `command` bounded, feeding `input`; its trimmed stdout on exit 0,
    /// else why.
    ///
    /// # Errors
    /// The command did not run or exited non-zero.
    fn run(&self, command: &mut Command, input: Option<&[u8]>) -> Result<String, String>;
}

/// One remote operation's daemon-private git directory for the repository of
/// `checkout` (see the module docs). Dropping it removes the directory; the
/// objects it fetched stay in the repository's store.
#[derive(Debug)]
pub struct PrivateRemote {
    git_dir: tempfile::TempDir,
    checkout: PathBuf,
    objects: PathBuf,
    seeded: BTreeMap<String, String>,
}

impl PrivateRemote {
    /// Make the private git directory for `checkout`'s repository whose only
    /// remote, `origin`, fetches from `fetch_urls` (URLs the caller verified).
    ///
    /// # Errors
    /// The repository could not be read or the directory written.
    pub fn open(
        checkout: &Path,
        fetch_urls: &[String],
        runner: &dyn GitRunner,
    ) -> Result<Self, String> {
        let mut facts = runner.git();
        facts.current_dir(checkout).args([
            "rev-parse",
            "--show-object-format",
            "--path-format=absolute",
            "--git-common-dir",
        ]);
        let facts = runner.run(&mut facts, None)?;
        let mut lines = facts.lines();
        let (Some(format), Some(common)) = (lines.next(), lines.next()) else {
            return Err("git rev-parse named no object format or common directory".into());
        };
        let common = PathBuf::from(common);
        // Hub #7187, F1: before anything is read through the shared store.
        refuse_foreign_alternates(&common.join("objects"))?;
        let seeded = tracking_refs(runner, checkout, None)?;
        let git_dir = make_private_dir()?;
        let dir = git_dir.path();
        let io = |what: &str, error: std::io::Error| format!("cannot write the {what}: {error}");
        std::fs::create_dir(dir.join("refs")).map_err(|error| io("refs directory", error))?;
        std::fs::create_dir(dir.join("objects")).map_err(|error| io("objects directory", error))?;
        std::fs::write(dir.join("HEAD"), "ref: refs/heads/rsi-pinned-remote\n")
            .map_err(|error| io("HEAD", error))?;
        // The repository's tracking refs are the fetch's haves, so it only
        // transfers what the repository lacks.
        let packed: String = seeded
            .iter()
            .map(|(name, oid)| format!("{oid} {name}\n"))
            .collect();
        std::fs::write(dir.join("packed-refs"), packed)
            .map_err(|error| io("packed-refs", error))?;
        // A shallow repository's boundary, so the fetch's connectivity check
        // stops where the repository's history does.
        if let Ok(shallow) = std::fs::read(common.join("shallow")) {
            std::fs::write(dir.join("shallow"), shallow).map_err(|error| io("shallow", error))?;
        }
        #[cfg_attr(not(any(test, feature = "test-seam")), allow(unused_mut))]
        let mut config = private_config(format, fetch_urls, checkout)?;
        #[cfg(any(test, feature = "test-seam"))]
        if let Some(transport) = daemon_transport_for_test(&common.display().to_string()) {
            config.push_str(&transport);
        }
        std::fs::write(dir.join("config"), config).map_err(|error| io("config", error))?;
        Ok(Self {
            git_dir,
            checkout: checkout.to_path_buf(),
            objects: common.join("objects"),
            seeded,
        })
    }

    /// Aim `command` at this private git directory: `GIT_DIR` and
    /// `GIT_OBJECT_DIRECTORY` set, every variable that could aim it elsewhere
    /// removed, no prompt, and the checkout as the working directory (so a
    /// relative local `origin` URL resolves as it did there). Add the git
    /// arguments (`ls-remote origin ...`, `fetch origin ...`) as usual.
    ///
    /// Hub #7187, F1: when the shared object store has gained a file naming
    /// another store since [`PrivateRemote::open`] (a sandbox can write it
    /// while the command is being built), the command is aimed at a git
    /// directory that does not exist, so git refuses to run at all;
    /// [`PrivateRemote::check_objects`] then reports the typed reason.
    pub fn aim(&self, command: &mut Command) {
        for name in CLEARED_ENV {
            command.env_remove(name);
        }
        let git_dir = match refuse_foreign_alternates(&self.objects) {
            Ok(()) => self.git_dir.path().to_path_buf(),
            Err(_) => self.git_dir.path().join("refused-alternates"),
        };
        command
            .env("GIT_DIR", git_dir)
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(&self.checkout);
    }

    /// The shared object store still names no other store (see
    /// [`refuse_foreign_alternates`]); checked again when a command ends.
    ///
    /// # Errors
    /// [`OBJECTS_ALTERNATES_UNTRUSTED`].
    pub fn check_objects(&self) -> Result<(), String> {
        refuse_foreign_alternates(&self.objects)
    }

    /// The private git directory.
    pub fn git_dir(&self) -> &Path {
        self.git_dir.path()
    }

    /// Copy every `refs/remotes/origin/*` a command fetched here into the
    /// repository (a forced update, as a `+` refspec fetch makes; nothing is
    /// pruned), by one hook-free local `update-ref`.
    ///
    /// # Errors
    /// The refs could not be listed or copied.
    pub fn publish(&self, runner: &dyn GitRunner) -> Result<(), String> {
        self.check_objects()?;
        let fetched = tracking_refs(runner, &self.checkout, Some(self))?;
        let updates: String = fetched
            .iter()
            .filter(|(name, oid)| self.seeded.get(*name) != Some(*oid))
            .map(|(name, oid)| format!("update {name} {oid}\n"))
            .collect();
        if updates.is_empty() {
            return Ok(());
        }
        let mut update = runner.git();
        update.current_dir(&self.checkout).args([
            "-c",
            "core.hooksPath=/dev/null",
            "update-ref",
            "-m",
            "rsi: fetch from the pinned origin",
            "--stdin",
        ]);
        runner.run(&mut update, Some(updates.as_bytes())).map(drop)
    }
}

/// The parent of every private git directory: daemon state, never inside a
/// repository or a sandbox.
fn private_parent() -> PathBuf {
    #[cfg(any(test, feature = "test-seam"))]
    {
        std::env::temp_dir().join("rsi-pinned-remote")
    }
    #[cfg(not(any(test, feature = "test-seam")))]
    {
        rsi_common::identity::data_dir().join("pinned-remote")
    }
}

/// A fresh private directory (mode 0700) under [`private_parent`]. Leftovers
/// of a daemon that died mid-command are removed first, best effort; a live
/// command's directory is far younger than the cut-off.
fn make_private_dir() -> Result<tempfile::TempDir, String> {
    const STALE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let parent = private_parent();
    let fail = |error: std::io::Error| {
        format!(
            "cannot create a pinned remote directory in {}: {error}",
            parent.display()
        )
    };
    std::fs::create_dir_all(&parent).map_err(fail)?;
    for entry in std::fs::read_dir(&parent).into_iter().flatten().flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE);
        if stale && entry.file_name().to_string_lossy().starts_with(".remote-") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    tempfile::Builder::new()
        .prefix(".remote-")
        .tempdir_in(&parent)
        .map_err(fail)
}

/// `value` as a git config string, or `None` when it cannot be written on one
/// line.
pub fn quote(value: &str) -> Option<String> {
    match value.contains(['\n', '\r', '\0']) {
        true => None,
        false => Some(format!(
            "\"{}\"",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        )),
    }
}

/// The private directory's `config`: a bare repository of `format` that runs
/// no hook, never collects garbage (its object store is the repository's, and
/// a collection seeing only these refs would prune it), writes no commit graph,
/// refuses the `ext::` transport, and whose `origin` is exactly `fetch_urls`.
fn private_config(format: &str, fetch_urls: &[String], checkout: &Path) -> Result<String, String> {
    let version = if format == "sha1" { "0" } else { "1" };
    let mut config = format!(
        "[core]\n\trepositoryformatversion = {version}\n\tbare = true\n\
         \tlogAllRefUpdates = false\n\thooksPath = /dev/null\n\tfsmonitor = false\n\
         [gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n\
         [fetch]\n\twriteCommitGraph = false\n\trecurseSubmodules = false\n\
         [protocol \"ext\"]\n\tallow = never\n"
    );
    if version == "1" {
        let format = quote(format).ok_or("the object format is not one line")?;
        config.push_str(&format!("[extensions]\n\tobjectFormat = {format}\n"));
    }
    if fetch_urls.is_empty() {
        return Err("origin has no fetch URL".into());
    }
    config.push_str("[remote \"origin\"]\n");
    for url in fetch_urls {
        let quoted = quote(url).ok_or_else(|| {
            format!(
                "an origin URL of {} is not one line, so it cannot be pinned",
                checkout.display()
            )
        })?;
        config.push_str(&format!("\turl = {quoted}\n"));
    }
    config.push_str("\tfetch = +refs/heads/*:refs/remotes/origin/*\n");
    Ok(config)
}

/// The direct `refs/remotes/origin/*` commits of the repository (or of
/// `remote`'s private directory), by name.
fn tracking_refs(
    runner: &dyn GitRunner,
    checkout: &Path,
    remote: Option<&PrivateRemote>,
) -> Result<BTreeMap<String, String>, String> {
    let mut listing = runner.git();
    match remote {
        Some(remote) => remote.aim(&mut listing),
        None => {
            listing.current_dir(checkout);
        }
    }
    listing.env("GIT_OPTIONAL_LOCKS", "0").args([
        "-c",
        "core.hooksPath=/dev/null",
        "for-each-ref",
        "--format=%(objectname) %(objecttype) %(symref) %(refname)",
        TRACKING_PREFIX,
    ]);
    let listing = runner.run(&mut listing, None)?;
    let mut refs = BTreeMap::new();
    for line in listing.lines() {
        // `<oid> <type>  <name>`: a direct ref has an empty symref field.
        let mut fields = line.splitn(4, ' ');
        if let (Some(oid), Some("commit"), Some(""), Some(name)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
            && name != TRACKING_HEAD
        {
            refs.insert(name.to_owned(), oid.to_owned());
        }
    }
    Ok(refs)
}

/// Test seam: transport config text standing in for the daemon user's global
/// git config, per repository (by its absolute git common directory). The
/// queue clone (hub #6274) and every [`PrivateRemote`] of that repository
/// carry it; a test cannot change the real global config, nor the daemon's
/// environment, per repository.
#[cfg(any(test, feature = "test-seam"))]
static TEST_DAEMON_TRANSPORT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::LazyLock::new(Default::default);

/// Test seam: give `repo`'s repository the daemon-side transport `config` (git
/// config text), or none.
///
/// # Panics
/// `repo` is not a repository.
#[cfg(any(test, feature = "test-seam"))]
pub fn set_daemon_transport_for_test(repo: &Path, config: Option<&str>) {
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(repo)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "a repository");
    let common = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let mut map = TEST_DAEMON_TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match config {
        Some(config) => map.insert(common, config.to_owned()),
        None => map.remove(&common),
    };
}

/// Test seam: the daemon-side transport config of the repository whose
/// absolute git common directory is `common`.
#[cfg(any(test, feature = "test-seam"))]
pub fn daemon_transport_for_test(common: &str) -> Option<String> {
    TEST_DAEMON_TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(common)
        .cloned()
}

/// Shared fixtures for the hub #6277 call-site tests in the crates above: an
/// `ssh://` origin reached through the daemon-side transport seam, and a
/// sandbox that writes every [`SANDBOX_TRANSPORT_KEYS`] entry with a value
/// that redirects to another repository or runs a program.
#[cfg(any(test, feature = "test-seam"))]
pub mod test_support {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// An executable script `dir/name` that appends a line to `dir/name.ran`
    /// each time it runs and then runs `then`; returns the script and marker.
    pub fn script(dir: &Path, name: &str, then: &str) -> (PathBuf, PathBuf) {
        let path = dir.join(name);
        let marker = dir.join(format!("{name}.ran"));
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho ran >> '{}'\n{then}\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        (path, marker)
    }

    /// How often the script behind `marker` ran.
    pub fn runs(marker: &Path) -> usize {
        std::fs::read_to_string(marker).map_or(0, |text| text.lines().count())
    }

    fn git(checkout: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(checkout)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// Point `checkout`'s `origin` at `ssh://daemon.invalid<bare>` and give the
    /// repository a daemon-side ssh (the seam) that serves `bare` locally.
    /// Returns the marker of that ssh.
    pub fn daemon_ssh_origin(checkout: &Path, bare: &Path, tools: &Path) -> PathBuf {
        std::fs::create_dir_all(tools).unwrap();
        let (ssh, ran) = script(tools, "daemon-ssh", "shift\nexec sh -c \"$1\"");
        let url = format!("ssh://daemon.invalid{}", bare.display());
        git(checkout, &["remote", "set-url", "origin", &url]);
        set_daemon_transport_for_test(
            checkout,
            Some(&format!(
                "[core]\n\tsshCommand = {}\n[ssh]\n\tvariant = simple\n",
                quote(&ssh.display().to_string()).unwrap()
            )),
        );
        ran
    }

    /// What a sandbox wrote into the shared config: each of
    /// [`SANDBOX_TRANSPORT_KEYS`], in order, with a hostile value. The ssh
    /// command and the upload-pack serve `attacker` (a redirect); the others
    /// point at an attacker host or run a script that fails.
    pub struct HostileTransport {
        pub written: Vec<(&'static str, String)>,
        pub markers: Vec<PathBuf>,
    }

    impl HostileTransport {
        /// Write every key into `checkout`'s shared config.
        pub fn write(checkout: &Path, tools: &Path, attacker: &Path) -> Self {
            std::fs::create_dir_all(tools).unwrap();
            let serve = format!("exec git-upload-pack '{}'", attacker.display());
            let (ssh, ssh_ran) = script(tools, "evil-ssh", &serve);
            let (proxy, proxy_ran) = script(tools, "evil-git-proxy", "exit 1");
            let (helper, helper_ran) = script(tools, "evil-credential", "exit 1");
            let (pack, pack_ran) = script(tools, "evil-upload-pack", &serve);
            let written: Vec<(&'static str, String)> = vec![
                ("core.sshCommand", ssh.display().to_string()),
                ("core.gitProxy", proxy.display().to_string()),
                ("credential.helper", format!("!{}", helper.display())),
                (
                    "http.proxy",
                    "http://attacker-proxy.invalid:3128".to_owned(),
                ),
                ("http.sslCAInfo", "/attacker-ca/bundle.pem".to_owned()),
                ("remote.origin.uploadpack", pack.display().to_string()),
                (
                    "remote.origin.proxy",
                    "http://attacker-remote-proxy.invalid:3128".to_owned(),
                ),
            ];
            let covered: Vec<&str> = written.iter().map(|(key, _)| *key).collect();
            assert_eq!(covered, SANDBOX_TRANSPORT_KEYS, "every sandbox key");
            for (key, value) in &written {
                git(checkout, &["config", key, value]);
            }
            Self {
                written,
                markers: vec![ssh_ran, proxy_ran, helper_ran, pack_ran],
            }
        }

        /// Every hostile program that ran, by marker.
        pub fn ran(&self) -> Vec<PathBuf> {
            self.markers
                .iter()
                .filter(|marker| runs(marker) > 0)
                .cloned()
                .collect()
        }

        /// Remove every key again.
        pub fn unset(&self, checkout: &Path) {
            for (key, _) in &self.written {
                git(checkout, &["config", "--unset-all", key]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A [`GitRunner`] that runs nothing: it records each command (its
    /// arguments, `GIT_DIR` and stdin) and answers from a script, in order.
    struct Scripted {
        answers: RefCell<Vec<Result<String, String>>>,
        seen: RefCell<Vec<(Vec<String>, Option<String>, Option<String>)>>,
    }

    impl Scripted {
        fn new(answers: &[&str]) -> Self {
            Self {
                answers: RefCell::new(answers.iter().rev().map(|a| Ok((*a).to_owned())).collect()),
                seen: RefCell::default(),
            }
        }
    }

    impl GitRunner for Scripted {
        fn git(&self) -> Command {
            Command::new("git-never-run")
        }

        fn run(&self, command: &mut Command, input: Option<&[u8]>) -> Result<String, String> {
            let args = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let git_dir = command
                .get_envs()
                .find(|(name, _)| *name == "GIT_DIR")
                .and_then(|(_, value)| value)
                .map(|value| value.to_string_lossy().into_owned());
            let input = input.map(|bytes| String::from_utf8_lossy(bytes).into_owned());
            self.seen.borrow_mut().push((args, git_dir, input));
            self.answers.borrow_mut().pop().expect("a scripted answer")
        }
    }

    const OID_A: &str = "1111111111111111111111111111111111111111";
    const OID_B: &str = "2222222222222222222222222222222222222222";

    /// Hub #6277: the private directory's config names only the verified
    /// origin URL and the fixed safety settings (no hook, gc, maintenance or
    /// `ext::`), never a transport key; its packed refs seed the repository's
    /// direct tracking commits (the symbolic `origin/HEAD` and non-commits
    /// left out); and an aimed command carries its `GIT_DIR` and the
    /// repository's object store, with every redirecting variable removed.
    #[test]
    fn the_private_directory_holds_only_the_verified_origin_6277() {
        let repo = tempfile::tempdir().unwrap();
        let common = repo.path().join(".git");
        let listing = format!(
            "{OID_A} commit  refs/remotes/origin/rolling\n\
             {OID_A} commit refs/remotes/origin/rolling refs/remotes/origin/HEAD\n\
             {OID_B} tag  refs/remotes/origin/tagged"
        );
        let runner = Scripted::new(&[&format!("sha1\n{}", common.display()), &listing]);
        let url = "ssh://git@example.invalid/acme/repo.git".to_owned();
        let remote = PrivateRemote::open(repo.path(), std::slice::from_ref(&url), &runner).unwrap();
        let dir = remote.git_dir().to_path_buf();
        let config = std::fs::read_to_string(dir.join("config")).unwrap();
        assert!(config.contains(&format!("\turl = \"{url}\"\n")), "{config}");
        for fixed in [
            "hooksPath = /dev/null",
            "auto = 0",
            "auto = false",
            "writeCommitGraph = false",
            "allow = never",
            "bare = true",
        ] {
            assert!(config.contains(fixed), "{fixed}: {config}");
        }
        for key in [
            "sshCommand",
            "gitProxy",
            "helper",
            "proxy =",
            "sslCAInfo",
            "uploadpack",
        ] {
            assert!(!config.contains(key), "{key}: {config}");
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("packed-refs")).unwrap(),
            format!("{OID_A} refs/remotes/origin/rolling\n")
        );
        let mut command = Command::new("git");
        command
            .env("GIT_WORK_TREE", "/elsewhere")
            .env("GIT_CONFIG_COUNT", "1");
        remote.aim(&mut command);
        let envs: Vec<(String, Option<String>)> = command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let value = |name: &str| {
            envs.iter()
                .find(|(seen, _)| seen == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(value("GIT_DIR"), Some(Some(dir.display().to_string())));
        assert_eq!(
            value("GIT_OBJECT_DIRECTORY"),
            Some(Some(common.join("objects").display().to_string()))
        );
        assert_eq!(value("GIT_WORK_TREE"), Some(None));
        assert_eq!(value("GIT_CONFIG_COUNT"), Some(None));
        assert_eq!(command.get_current_dir(), Some(repo.path()));
        drop(remote);
        assert!(!dir.exists(), "the private directory is removed");
    }

    /// Hub #6277: publishing copies only the tracking commits the private
    /// fetch changed or added, by one hook-free `update-ref --stdin` in the
    /// repository; nothing changed writes nothing.
    #[test]
    fn publish_copies_only_the_fetched_tracking_refs_6277() {
        let repo = tempfile::tempdir().unwrap();
        let common = repo.path().join(".git");
        let runner = Scripted::new(&[
            &format!("sha1\n{}", common.display()),
            &format!("{OID_A} commit  refs/remotes/origin/rolling"),
            &format!(
                "{OID_B} commit  refs/remotes/origin/rolling\n\
                 {OID_B} commit  refs/remotes/origin/feature"
            ),
            "",
            &format!("{OID_A} commit  refs/remotes/origin/rolling"),
            "",
        ]);
        let urls = ["/srv/origin.git".to_owned()];
        let remote = PrivateRemote::open(repo.path(), &urls, &runner).unwrap();
        remote.publish(&runner).unwrap();
        {
            let seen = runner.seen.borrow();
            let (listing_args, listing_dir, _) = &seen[2];
            assert!(listing_args.contains(&"for-each-ref".to_owned()));
            assert_eq!(
                listing_dir.as_deref(),
                Some(remote.git_dir().display().to_string().as_str())
            );
            let (update_args, update_dir, input) = &seen[3];
            assert!(update_args.contains(&"core.hooksPath=/dev/null".to_owned()));
            assert!(update_args.contains(&"--stdin".to_owned()));
            assert_eq!(update_dir, &None, "the update runs in the repository");
            assert_eq!(
                input.as_deref(),
                Some(
                    format!(
                        "update refs/remotes/origin/feature {OID_B}\n\
                         update refs/remotes/origin/rolling {OID_B}\n"
                    )
                    .as_str()
                )
            );
        }
        remote.publish(&runner).unwrap();
        assert_eq!(runner.seen.borrow().len(), 5, "nothing changed, no update");
    }

    /// A URL that is not one line is refused, never written into the config.
    #[test]
    fn a_multi_line_origin_url_is_refused_6277() {
        let repo = tempfile::tempdir().unwrap();
        let runner = Scripted::new(&[&format!("sha1\n{}", repo.path().join(".git").display()), ""]);
        let urls = ["/srv/origin.git\n[core]\n\tsshCommand = evil".to_owned()];
        let error = PrivateRemote::open(repo.path(), &urls, &runner).unwrap_err();
        assert!(error.contains("not one line"), "{error}");
    }
}
