//! Hub #6277: every daemon remote git command (`ls-remote`, `fetch`) whose
//! repository is a checkout (a sandbox or the operator checkout, which share
//! the repository's sandbox-writable `.git/config`) runs in a daemon-private
//! git directory whose only remote is the URL the daemon's pin verified
//! ([`origin_pin`], hub #6208), never in the checkout itself. The directory and
//! why it neutralises every sandbox-written transport key (the
//! [`SANDBOX_TRANSPORT_KEYS`], their URL-scoped forms, `url.*.insteadOf`) live
//! in `rsid_config::pinned_remote`; this wrapper adds the pin, checked when the
//! directory is made (that check yields the URLs) and again in
//! [`PinnedRemote::settle`]: a rewrite while the command ran no longer changes
//! where it went, but still makes its answer unusable.

use super::{ProcessLimits, capture_bounded_with_limits, git_command, origin_pin};
use rsid_config::pinned_remote::{GitRunner, PrivateRemote};
use std::path::{Path, PathBuf};
use std::process::Command;

pub use rsid_config::pinned_remote::{
    OBJECTS_ALTERNATES_UNTRUSTED, SANDBOX_TRANSPORT_KEYS, refuse_foreign_alternates,
    refuse_foreign_alternates_of,
};
#[cfg(any(test, feature = "test-seam"))]
pub use rsid_config::pinned_remote::{
    daemon_transport_for_test, set_daemon_transport_for_test, test_support,
};

/// The store's bounded git as a [`GitRunner`] (a ref listing or `update-ref`
/// batch of a project with thousands of branches fits).
struct StoreGit;

impl GitRunner for StoreGit {
    fn git(&self) -> Command {
        git_command()
    }

    fn run(&self, command: &mut Command, input: Option<&[u8]>) -> Result<String, String> {
        const MAX: usize = 16 * 1024 * 1024;
        let limits = ProcessLimits {
            max_stdout_bytes: MAX,
            max_stdin_bytes: MAX,
            ..ProcessLimits::default()
        };
        let output = capture_bounded_with_limits(command, "pinned remote ref", input, limits)
            .map_err(|error| error.to_string())?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        match output.status.success() {
            true => Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned()),
            false => Err(format!(
                "git exit {:?}: {}",
                output.status.code(),
                stderr.trim()
            )),
        }
    }
}

/// One remote operation against the pinned `origin` of a checkout's
/// repository. Dropping it removes its private directory; fetched objects stay
/// in the repository's store.
#[derive(Debug)]
pub struct PinnedRemote {
    inner: PrivateRemote,
    checkout: PathBuf,
}

impl PinnedRemote {
    /// Verify `checkout`'s `origin` against the daemon's pin and make the
    /// private git directory. `Ok(None)`: the repository has no `origin`.
    ///
    /// # Errors
    /// [`origin_pin::ORIGIN_URL_UNTRUSTED`] when `origin` is off the pin;
    /// otherwise why the directory could not be made.
    pub fn open(checkout: &Path) -> Result<Option<Self>, String> {
        let Some(origin) = origin_pin::verify(checkout)? else {
            return Ok(None);
        };
        let inner = PrivateRemote::open(checkout, &origin.fetch_urls, &StoreGit)?;
        let checkout = checkout.to_path_buf();
        Ok(Some(Self { inner, checkout }))
    }

    /// Aim `command` at the private directory (`GIT_DIR`,
    /// `GIT_OBJECT_DIRECTORY`, the checkout as working directory); add the git
    /// arguments (`ls-remote origin ...`, `fetch origin ...`) as usual.
    pub fn aim(&self, command: &mut Command) {
        self.inner.aim(command);
    }

    /// The private git directory.
    pub fn git_dir(&self) -> &Path {
        self.inner.git_dir()
    }

    /// Check the pin again after a remote command (#6208), then, with
    /// `publish`, copy the `refs/remotes/origin/*` it fetched into the
    /// repository.
    ///
    /// # Errors
    /// [`origin_pin::ORIGIN_URL_UNTRUSTED`] when `origin` left the pin while
    /// the command ran, `objects_alternates_untrusted` when the shared object
    /// store gained an alternates file (#7187); otherwise why the refs could not
    /// be copied.
    pub fn settle(&self, publish: bool) -> Result<(), String> {
        self.inner.check_objects()?;
        origin_pin::verify(&self.checkout)?;
        match publish {
            true => self.inner.publish(&StoreGit),
            false => Ok(()),
        }
    }
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
mod tests {
    use super::test_support::*;
    use super::*;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn commit(repo: &Path, message: &str) {
        git(
            repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                message,
            ],
        );
    }

    /// `origin.git` (main and rolling), `attacker.git` (a different history),
    /// and `checkout`, a clone of origin with a linked sandbox worktree.
    struct Fixture {
        dir: tempfile::TempDir,
        origin: PathBuf,
        attacker: PathBuf,
        checkout: PathBuf,
        sandbox: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        std::fs::create_dir(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        commit(&seed, "base");
        git(&seed, &["branch", "rolling"]);
        git(dir.path(), &["clone", "-q", "--bare", "seed", "origin.git"]);
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        git(&other, &["init", "-q", "-b", "main"]);
        commit(&other, "attacker");
        git(&other, &["branch", "rolling"]);
        git(
            dir.path(),
            &["clone", "-q", "--bare", "other", "attacker.git"],
        );
        git(dir.path(), &["clone", "-q", "origin.git", "checkout"]);
        let checkout = dir.path().join("checkout");
        let sandbox = dir.path().join("sandbox");
        git(
            &checkout,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sandbox",
                sandbox.to_str().unwrap(),
            ],
        );
        Fixture {
            origin: dir.path().join("origin.git"),
            attacker: dir.path().join("attacker.git"),
            checkout,
            sandbox,
            dir,
        }
    }

    /// Advance origin's `rolling` (and `main`) by one commit; returns the tip.
    fn advance_origin(fx: &Fixture, message: &str) -> String {
        let pusher = fx.dir.path().join(format!("pusher-{message}"));
        git(
            fx.dir.path(),
            &["clone", "-q", "origin.git", pusher.to_str().unwrap()],
        );
        commit(&pusher, message);
        git(
            &pusher,
            &["push", "-q", "origin", "HEAD:rolling", "HEAD:main"],
        );
        git(&pusher, &["rev-parse", "HEAD"])
    }

    /// Hub #6277: a command aimed by a [`PinnedRemote`] reads none of the
    /// sandbox-written transport keys, nor an `insteadOf` or URL rewrite made
    /// after it was opened: git sees the daemon's values only.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_pinned_remote_reads_no_sandbox_written_transport_key_6277() {
        let fx = fixture();
        let remote = PinnedRemote::open(&fx.checkout).unwrap().unwrap();
        let hostile =
            HostileTransport::write(&fx.sandbox, &fx.dir.path().join("tools"), &fx.attacker);
        let insteadof = format!("url.{}.insteadOf", fx.attacker.display());
        git(
            &fx.sandbox,
            &["config", &insteadof, &fx.origin.display().to_string()],
        );
        let aimed = |args: &[&str]| -> (bool, String) {
            let mut command = git_command();
            remote.aim(&mut command);
            let output = command.args(args).output().unwrap();
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )
        };
        for (key, value) in &hostile.written {
            let (_, seen) = aimed(&["config", "--get-all", key]);
            assert!(!seen.contains(value.as_str()), "{key} reached git: {seen}");
        }
        // Every URL-scoped form too: nothing of the shared config is read.
        let (_, listed) = aimed(&["config", "--list", "--show-origin"]);
        assert!(
            !listed.contains(&fx.checkout.join(".git/config").display().to_string()),
            "{listed}"
        );
        assert!(!listed.contains("attacker"), "{listed}");
        let (ok, url) = aimed(&["remote", "get-url", "origin"]);
        assert!(ok);
        assert_eq!(url, fx.origin.display().to_string());
        // The shared config really carries them (the sandbox wrote it).
        assert_eq!(
            git(&fx.checkout, &["config", "--get", "core.sshCommand"]),
            hostile.written[0].1
        );
    }

    /// Hub #6277, settlement: every settlement read of origin (the default
    /// branch listing and fetch, the target listing and fetch, the published
    /// fast-forward proof) still reaches the pinned origin through the daemon's
    /// own ssh while a sandbox has written every transport key: none of the
    /// hostile programs runs, the answers are origin's, not the attacker's, and
    /// the fetched tracking refs reach the repository.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_origin_reads_ignore_sandbox_written_transport_keys_6277() {
        let fx = fixture();
        let tools = fx.dir.path().join("tools");
        let daemon_ran = daemon_ssh_origin(&fx.checkout, &fx.origin, &tools);
        let hostile = HostileTransport::write(&fx.sandbox, &tools, &fx.attacker);
        let tip = advance_origin(&fx, "two");
        let before = runs(&daemon_ran);
        assert_eq!(
            super::super::fetch_origin_default_branch_locked(&fx.checkout)
                .unwrap()
                .as_deref(),
            Some(tip.as_str())
        );
        assert!(
            super::super::origin_advertises_branch_locked(&fx.checkout, "refs/heads/main").unwrap()
        );
        super::super::fetch_settlement_target_locked(&fx.checkout, None).unwrap();
        assert_eq!(
            super::super::fetch_published_rolling_tip(&fx.checkout).unwrap(),
            tip
        );
        assert!(runs(&daemon_ran) >= before + 4, "the daemon's ssh ran");
        assert_eq!(
            hostile.ran(),
            Vec::<PathBuf>::new(),
            "a hostile program ran"
        );
        assert_eq!(
            git(&fx.checkout, &["rev-parse", "refs/remotes/origin/rolling"]),
            tip
        );
        assert_eq!(
            git(&fx.checkout, &["rev-parse", "refs/remotes/origin/main"]),
            tip
        );
        assert!(git(&fx.checkout, &["for-each-ref", "refs/seed/ff-source"]).is_empty());
        // Without the keys the same reads agree (the hostile values changed
        // nothing).
        hostile.unset(&fx.sandbox);
        assert_eq!(
            super::super::fetch_published_rolling_tip(&fx.checkout).unwrap(),
            tip
        );
        set_daemon_transport_for_test(&fx.checkout, None);
    }

    /// The private directory is removed with the handle, and the fetched
    /// objects stay in the repository's store.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_pinned_fetch_leaves_its_objects_in_the_repository_and_no_directory_6277() {
        let fx = fixture();
        let tip = advance_origin(&fx, "three");
        let remote = PinnedRemote::open(&fx.sandbox).unwrap().unwrap();
        let dir = remote.git_dir().to_path_buf();
        let mut fetch = git_command();
        remote.aim(&mut fetch);
        let status = fetch
            .args(["fetch", "--quiet", "--no-tags", "origin", "rolling"])
            .status()
            .unwrap();
        assert!(status.success());
        remote.settle(true).unwrap();
        drop(remote);
        assert!(!dir.exists());
        assert_eq!(
            git(&fx.checkout, &["rev-parse", "refs/remotes/origin/rolling"]),
            tip
        );
        git(
            &fx.checkout,
            &["cat-file", "-e", &format!("{tip}^{{commit}}")],
        );
        // A repository without origin has nothing to reach.
        git(&fx.checkout, &["remote", "remove", "origin"]);
        assert!(PinnedRemote::open(&fx.checkout).unwrap().is_none());
    }
}

/// Hub #7187, F1: the evidence that git follows `objects/info/alternates` in
/// the shared object directory, so a worker-writable file there reaches the
/// daemon's unfenced push.
#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
mod alternates_evidence_7187 {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A commit that only a store outside the repository holds (what the
    /// fence hides from the worker), the origin, and a checkout of the origin.
    struct Fixture {
        dir: tempfile::TempDir,
        origin: PathBuf,
        checkout: PathBuf,
        secret_objects: PathBuf,
        secret: String,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        std::fs::create_dir(&seed).unwrap();
        let commit = |repo: &Path, message: &str| {
            git(
                repo,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    message,
                ],
            );
            git(repo, &["rev-parse", "HEAD"])
        };
        git(&seed, &["init", "-q", "-b", "main"]);
        commit(&seed, "base");
        git(dir.path(), &["clone", "-q", "--bare", "seed", "origin.git"]);
        git(dir.path(), &["clone", "-q", "origin.git", "checkout"]);
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        git(&other, &["init", "-q", "-b", "main"]);
        let secret = commit(&other, "secret only the fence hides");
        Fixture {
            origin: dir.path().join("origin.git"),
            checkout: dir.path().join("checkout"),
            secret_objects: other.join(".git/objects"),
            secret,
            dir,
        }
    }

    /// Plain git with no daemon code, environment set as [`PinnedRemote::aim`]
    /// sets it for every daemon remote command (the private git directory and
    /// the repository's own shared object store), so the evidence is about git
    /// and not about the refusal.
    fn aimed(fx: &Fixture, remote: &PinnedRemote, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .args(args)
            .env("GIT_DIR", remote.git_dir())
            .env("GIT_OBJECT_DIRECTORY", fx.checkout.join(".git/objects"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(&fx.checkout)
            .output()
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn git_follows_a_worker_written_alternates_file_in_the_shared_objects_7187() {
        let fx = fixture();
        let secret = fx.secret.as_str();
        let remote = PinnedRemote::open(&fx.checkout).unwrap().unwrap();
        let has = |repo: &Path| {
            Command::new("git")
                .args(["cat-file", "-e", secret])
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        };
        assert!(!has(&fx.checkout), "the repository does not hold it");
        assert!(!has(&fx.origin), "origin does not hold it");
        let probe = aimed(&fx, &remote, &["cat-file", "-e", secret]);
        assert!(!probe.status.success(), "before the file, nothing reads it");
        // What a worker with the shared `objects` as a write root can do.
        std::fs::create_dir_all(fx.checkout.join(".git/objects/info")).unwrap();
        std::fs::write(
            fx.checkout.join(".git/objects/info/alternates"),
            format!("{}\n", fx.secret_objects.display()),
        )
        .unwrap();
        let read = aimed(&fx, &remote, &["cat-file", "-t", secret]);
        assert_eq!(
            String::from_utf8_lossy(&read.stdout).trim(),
            "commit",
            "git follows the file: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        let push = aimed(
            &fx,
            &remote,
            &[
                "push",
                "--porcelain",
                "origin",
                &format!("{secret}:refs/heads/seed/leak"),
            ],
        );
        assert!(
            push.status.success(),
            "{}",
            String::from_utf8_lossy(&push.stderr)
        );
        assert!(
            has(&fx.origin),
            "the push carried the hidden object to origin"
        );
    }

    fn write_alternates(fx: &Fixture, text: &str) {
        let info = fx.checkout.join(".git/objects/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("alternates"), text).unwrap();
    }

    fn origin_has(fx: &Fixture) -> bool {
        Command::new("git")
            .args(["cat-file", "-e", &fx.secret])
            .current_dir(&fx.origin)
            .status()
            .unwrap()
            .success()
    }

    /// F1: a file naming another store, already there when a remote
    /// operation starts, refuses it typed; nothing reaches origin.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn an_alternates_file_present_at_open_refuses_the_remote_7187() {
        let fx = fixture();
        write_alternates(&fx, &format!("{}\n", fx.secret_objects.display()));
        let error = PinnedRemote::open(&fx.checkout).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
        assert!(error.contains("alternates"), "{error}");
        assert!(!origin_has(&fx));
        // The operator removes it: the remote works again.
        std::fs::remove_file(fx.checkout.join(".git/objects/info/alternates")).unwrap();
        assert!(PinnedRemote::open(&fx.checkout).unwrap().is_some());
        // A file that names nothing (blank and comment lines) is no store.
        write_alternates(&fx, "\n# nothing here\n");
        assert!(PinnedRemote::open(&fx.checkout).unwrap().is_some());
        // `http-alternates` and a symlinked `info` are refused too.
        std::fs::write(
            fx.checkout.join(".git/objects/info/http-alternates"),
            "http://attacker.invalid/objects\n",
        )
        .unwrap();
        assert!(
            PinnedRemote::open(&fx.checkout)
                .unwrap_err()
                .starts_with(OBJECTS_ALTERNATES_UNTRUSTED)
        );
    }

    /// F1: a file written while the operation is being built (after `open`)
    /// still stops the push: the command is aimed at no git directory, and
    /// `settle` reports the typed refusal.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn an_alternates_file_written_after_open_stops_the_push_7187() {
        let fx = fixture();
        let remote = PinnedRemote::open(&fx.checkout).unwrap().unwrap();
        write_alternates(&fx, &format!("{}\n", fx.secret_objects.display()));
        let mut push = Command::new("git");
        remote.aim(&mut push);
        let output = push
            .args([
                "push",
                "--porcelain",
                "origin",
                &format!("{}:refs/heads/seed/leak", fx.secret),
            ])
            .output()
            .unwrap();
        assert!(!output.status.success(), "the aimed push must not run");
        assert!(!origin_has(&fx), "nothing reached origin");
        let error = remote.settle(false).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
        let error = remote.settle(true).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
    }

    /// A private sandbox as the daemon allocates it: a shared clone of the
    /// hub (`checkout`) in a UUID-named directory, whose `.git/objects/info/
    /// alternates` names the hub's objects, plus the hub's pin for its id.
    fn private_sandbox(fx: &Fixture, pinned: bool) -> PathBuf {
        let id = "6b1f1d1e-3c7c-4f55-9a1e-0c8b9f0d4a11";
        let root = fx.dir.path().join(id);
        git(
            fx.dir.path(),
            &[
                "clone",
                "-sqn",
                "--",
                fx.checkout.to_str().unwrap(),
                root.to_str().unwrap(),
            ],
        );
        git(
            &root,
            &["config", "remote.origin.url", fx.origin.to_str().unwrap()],
        );
        if pinned {
            git(
                &fx.checkout,
                &["update-ref", &format!("refs/seed/sources/{id}"), "HEAD"],
            );
        }
        root
    }

    fn private_alternates(root: &Path) -> PathBuf {
        root.join(".git/objects/info/alternates")
    }

    /// Review of #7187, finding 1: the alternates a private sandbox's clone
    /// carries name its hub by design; they must not refuse the daemon's reads
    /// (queue claim, settlement), here `PinnedRemote::open` and the check the
    /// queue claim runs.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_daemon_written_private_sandbox_alternates_is_not_refused_7187() {
        let fx = fixture();
        let root = private_sandbox(&fx, true);
        let text = std::fs::read_to_string(private_alternates(&root)).unwrap();
        assert!(text.contains(".git/objects"), "{text}");
        assert!(refuse_foreign_alternates(&root.join(".git/objects")).is_ok());
        assert!(PinnedRemote::open(&root).unwrap().is_some());
        assert!(
            PinnedRemote::open(&root)
                .unwrap()
                .unwrap()
                .settle(false)
                .is_ok()
        );
    }

    /// Hub #7368: a private sandbox whose `.git/objects` is a symlink into
    /// another store (a sibling sandbox's, whose alternates name the same hub)
    /// is refused, though the alternates read through it would pass.
    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_symlinked_private_sandbox_object_store_is_refused_7368() {
        let fx = fixture();
        let root = private_sandbox(&fx, true);
        let objects = root.join(".git/objects");
        let sibling = fx.dir.path().join("sibling-objects");
        std::fs::rename(&objects, &sibling).unwrap();
        std::os::unix::fs::symlink(&sibling, &objects).unwrap();
        let error = refuse_foreign_alternates(&objects).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
        assert!(error.contains("is not a plain directory"), "{error}");
        assert!(refuse_foreign_alternates_of(&objects, &fx.checkout).is_err());
        assert!(PinnedRemote::open(&root).is_err());
        std::fs::remove_file(&objects).unwrap();
        std::fs::rename(&sibling, &objects).unwrap();
        assert!(refuse_foreign_alternates(&objects).is_ok());
    }

    /// The hub proves a private sandbox's alternates: with no pin the hub
    /// wrote for it, or with the file rewritten, the store is refused.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_worker_rewritten_private_sandbox_alternates_is_refused_7187() {
        let fx = fixture();
        // No pin for this sandbox in the hub: the file is not the daemon's, so
        // the hub proof fails and the origin read is refused before any store
        // is opened (hub #7264).
        let unpinned = private_sandbox(&fx, false);
        let error = PinnedRemote::open(&unpinned).unwrap_err();
        assert!(
            error.starts_with(origin_pin::ORIGIN_URL_UNTRUSTED),
            "{error}"
        );
        std::fs::remove_dir_all(&unpinned).unwrap();
        let root = private_sandbox(&fx, true);
        let hub = std::fs::read_to_string(private_alternates(&root)).unwrap();
        let objects = root.join(".git/objects");
        // Another store instead of the hub, or besides it.
        for text in [
            format!("{}\n", fx.secret_objects.display()),
            format!("{hub}{}\n", fx.secret_objects.display()),
            "../../../hub/.git/objects\n".to_string(),
        ] {
            std::fs::write(private_alternates(&root), text).unwrap();
            let error = refuse_foreign_alternates(&objects).unwrap_err();
            assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
            assert!(PinnedRemote::open(&root).is_err());
        }
        std::fs::write(private_alternates(&root), &hub).unwrap();
        assert!(PinnedRemote::open(&root).unwrap().is_some());
        // The hub's own store naming another store ends the chain: refused.
        write_alternates(&fx, &format!("{}\n", fx.secret_objects.display()));
        let error = PinnedRemote::open(&root).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
    }

    /// Run `f` on a thread and fail, rather than hang, when it does not return
    /// within a generous limit.
    #[cfg(unix)]
    fn promptly<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(f());
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the alternates check returns promptly")
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        nix::unistd::mkfifo(
            path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
    }

    /// Hub #7394: a worker-built fake hub inside the private root, holding a
    /// loose pin for the sandbox's id, passes the structural proof, but the
    /// check against the canonical repository (the one `AgentPublishSource`
    /// runs) refuses it. With no loose pin, a fake hub whose `packed-refs` is
    /// `/dev/zero` or a FIFO is refused promptly instead of exhausting or
    /// blocking the daemon, and so is an alternates file swapped for a FIFO.
    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_fake_hub_is_refused_against_the_canonical_repository_and_never_hangs_7394() {
        let fx = fixture();
        let root = private_sandbox(&fx, true);
        let objects = root.join(".git/objects");
        assert!(refuse_foreign_alternates_of(&objects, &fx.checkout).is_ok());
        let id = root.file_name().unwrap().to_str().unwrap().to_owned();
        let fake_git = root.join("h/.git");
        std::fs::create_dir_all(fake_git.join("objects")).unwrap();
        let loose = fake_git.join(format!("refs/seed/sources/{id}"));
        std::fs::create_dir_all(loose.parent().unwrap()).unwrap();
        std::fs::write(&loose, format!("{}\n", "a".repeat(40))).unwrap();
        std::fs::write(
            private_alternates(&root),
            format!("{}\n", fake_git.join("objects").display()),
        )
        .unwrap();
        assert!(
            refuse_foreign_alternates(&objects).is_ok(),
            "the structural proof alone accepts the fake hub"
        );
        let error = refuse_foreign_alternates_of(&objects, &fx.checkout).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
        // No loose pin: the proof reads the fake hub's packed-refs, bounded.
        std::fs::remove_file(&loose).unwrap();
        let packed = fake_git.join("packed-refs");
        std::os::unix::fs::symlink("/dev/zero", &packed).unwrap();
        let check = |objects: &Path| {
            let objects = objects.to_path_buf();
            promptly(move || refuse_foreign_alternates(&objects))
        };
        let error = check(&objects).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
        std::fs::remove_file(&packed).unwrap();
        make_fifo(&packed);
        let error = check(&objects).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
        // The alternates file itself swapped for a FIFO.
        std::fs::remove_file(private_alternates(&root)).unwrap();
        make_fifo(&private_alternates(&root));
        let error = check(&objects).unwrap_err();
        assert!(error.contains("is not a small regular file"), "{error}");
    }

    /// F1: a symlinked `objects/info` is refused without being read.
    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_symlinked_objects_info_is_refused_7187() {
        let fx = fixture();
        let info = fx.checkout.join(".git/objects/info");
        let elsewhere = fx.dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let _ = std::fs::remove_dir_all(&info);
        std::os::unix::fs::symlink(&elsewhere, &info).unwrap();
        let error = PinnedRemote::open(&fx.checkout).unwrap_err();
        assert!(error.starts_with(OBJECTS_ALTERNATES_UNTRUSTED), "{error}");
    }
}
