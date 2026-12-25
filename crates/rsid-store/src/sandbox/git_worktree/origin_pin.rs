//! Hub #6208: the daemon-owned pin of each repository's `origin` URL.
//!
//! Every sandbox is a linked worktree of its project's repository, so all of
//! them share the repository's common `.git/config`, and a sandbox can rewrite
//! `remote.origin.url`, `remote.origin.pushurl` or add a `url.*.insteadOf` rule
//! there. The merge queue (enqueue derivation, claim, the queue-private clone,
//! the lander) and settlement read and publish against `origin`, so without a
//! pin they would follow whatever URL the shared config names now.
//!
//! The pin is daemon state, not repository state: one file per repository
//! (keyed by its canonical git common directory) under the daemon's data
//! directory (`~/.rsi-seed/origin-pins/`), holding SHA-256 digests of the resolved
//! fetch and push URL lists (`git remote get-url --all [--push] origin`, which
//! apply `insteadOf` and `pushInsteadOf`). Only digests are kept, so a URL
//! carrying credentials is never copied into another file. A repository's
//! first verification records its pin (trust on first use). Since hub #7187
//! that first verification is the repository's first sandbox allocation, before
//! any worker can write the shared config, and a read that must not record one
//! ([`verify_recorded`], used by `AgentPublishSource`) refuses a repository with
//! no pin [`ORIGIN_PIN_MISSING`]; every later
//! verification refuses a different resolved URL with [`ORIGIN_URL_UNTRUSTED`]. A
//! repository with no `origin` remote has nothing to pin.
//!
//! Hub #7264: a read through a sandbox root (a UUID-named directory, private
//! or linked) never records a pin, because what it resolves comes from config
//! its worker can write; with no pin it is refused [`ORIGIN_URL_UNTRUSTED`].
//! A private sandbox is keyed to its hub only through the hub's proof (its
//! `refs/seed/sources/<id>`); when that proof fails the read is refused
//! [`ORIGIN_URL_UNTRUSTED`], never keyed to the sandbox's own `.git`.
//!
//! Re-pinning after an intended move of `origin` is an operator repair: remove
//! the pin file the refusal names, and the next sandbox allocation (or a queue
//! or settlement read of the hub itself) pins the new URL.
//!
//! Pins recorded before `worker_fs_isolation = enforce` (review d24dc8c3
//! finding 4, hub #7264): any pin recorded while workers could still write the
//! hub's `.git/config` came from config a worker could have changed. Before
//! enforce is claimed, the operator re-attests every `~/.rsi-seed/origin-pins/*.json`:
//! with enforce on, confirm each project's hub `git remote get-url --all
//! [--push] origin` is the intended URL, then remove the pin files; each
//! project's next sandbox allocation re-pins from the hub config workers can no
//! longer write. The procedure is in `docs/agents/rsid-rpc-contracts.md`.
//!
//! Tests: under `test-seam` a repository is verified only when a test
//! registered a pin directory for it ([`pin_dir_for_test`]); every other
//! fixture repository is resolved but not pinned, so fixtures that point
//! `origin` somewhere else on purpose (an unreachable remote) keep their
//! meaning and no test writes into the operator's `~/.rsi-seed`.

use super::run_git_raw;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The typed refusal of a repository whose resolved `origin` differs from the
/// daemon's pin (or whose pin cannot be read or written).
pub const ORIGIN_URL_UNTRUSTED: &str = "origin_url_untrusted";

/// The typed refusal of [`verify_recorded`] for a repository with no pin.
pub const ORIGIN_PIN_MISSING: &str = "origin_pin_missing";

/// The version of the pin file format.
const PIN_VERSION: u32 = 1;

/// `origin` as git resolves it: every fetch URL and every push URL, after
/// `url.*.insteadOf` / `url.*.pushInsteadOf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOrigin {
    pub fetch_urls: Vec<String>,
    pub push_urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PinRecord {
    version: u32,
    repository: String,
    fetch_sha256: String,
    push_sha256: String,
}

fn digest(urls: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"rsi-origin-pin-v1\0");
    for url in urls {
        hasher.update(url.as_bytes());
        hasher.update(b"\0");
    }
    hex::encode(hasher.finalize())
}

/// FNV-1a of the repository key: a stable, path-free file name.
fn file_key(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn git_lines(repo: &Path, args: &[&str]) -> Result<(Option<i32>, String), String> {
    let output = run_git_raw(repo, args, "observe origin remote URL").map_err(|error| {
        format!("{ORIGIN_URL_UNTRUSTED}: cannot read the origin remote: {error}")
    })?;
    Ok((
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).trim().to_owned(),
    ))
}

/// The canonical git common directory of `repo`: the repository identity every
/// worktree of it shares, and so the key of its pin.
fn repository_key(repo: &Path) -> Result<String, String> {
    repository_identity(repo).map(|identity| identity.key)
}

/// A repository's pin key, and whether a verification of it may record the
/// first pin.
struct RepositoryIdentity {
    key: String,
    /// False for a read through a sandbox (#7394, #7264): it resolves `origin`
    /// from config a worker can write (a private sandbox's own `.git/config`,
    /// a linked sandbox's `config.worktree`), so it never seeds a
    /// trust-on-first-use pin; a missing pin is refused instead.
    may_record: bool,
}

/// [`repository_key`] plus whether the key may be pinned on first use.
///
/// A private sandbox (a UUID-named root with its own `.git` directory, #7172)
/// is keyed to the hub its alternates name, proven by the pin the hub holds
/// for it (review of #7187, finding 5): one pin per project, not one
/// trust-on-first-use pin per sandbox recorded after its worker could already
/// write that sandbox's config. Both the alternates and the hub they name are
/// worker-chosen, so a worker can build a fake hub holding a loose
/// `refs/seed/sources/<id>` (#7394), or drop the alternates so the sandbox keys
/// to itself. Neither is trusted on the pin's presence: a private sandbox's key
/// never records a pin. It is verified only against a pin the daemon already
/// holds, and the daemon records a hub's pin only when it allocates the first
/// sandbox from the custody row's canonical repository, so only the canonical
/// repository's pin can pass. A private sandbox whose hub proof fails
/// (alternates removed, rewritten or given a second line, no hub pin for its
/// id) is refused [`ORIGIN_URL_UNTRUSTED`] (hub #7264), never keyed to its own
/// `.git`.
///
/// Any read through a sandbox root (the UUID-named directory the daemon names,
/// which its worker cannot rename, unlike a `.git` file or `commondir` inside
/// it) never records either (hub #7264): a linked sandbox resolves `origin`
/// from the shared config plus its own `config.worktree`, and a redirected one
/// from wherever its worker pointed git.
fn repository_identity(repo: &Path) -> Result<RepositoryIdentity, String> {
    match git_lines(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )? {
        (Some(0), common) if !common.is_empty() => {
            let common = PathBuf::from(common);
            let common = std::fs::canonicalize(&common).unwrap_or(common);
            if !rsid_core::sandbox_git::is_private_sandbox_common(&common) {
                let through_sandbox = std::fs::canonicalize(repo)
                    .ok()
                    .as_deref()
                    .and_then(rsid_core::sandbox_git::root_id)
                    .is_some();
                return Ok(RepositoryIdentity {
                    key: common.display().to_string(),
                    may_record: !through_sandbox,
                });
            }
            let hub_common = rsid_core::sandbox_git::private_sandbox_hub_objects(&common)
                .and_then(|objects| objects.parent().map(Path::to_path_buf))
                .and_then(|hub| std::fs::canonicalize(hub).ok());
            match hub_common {
                Some(hub) => Ok(RepositoryIdentity {
                    key: hub.display().to_string(),
                    may_record: false,
                }),
                None => Err(format!(
                    "{ORIGIN_URL_UNTRUSTED}: {} is a private sandbox whose hub proof failed (its objects/info/alternates does not name exactly one hub object store holding the daemon's refs/seed/sources/<id> pin for it); refusing to key its origin to its own worker-writable config",
                    common.display()
                )),
            }
        }
        _ => Err(format!(
            "{ORIGIN_URL_UNTRUSTED}: {} is not a repository git can name",
            repo.display()
        )),
    }
}

/// `origin` of `repo` as git resolves it now, `None` when it has no `origin`
/// remote.
///
/// # Errors
/// Git could not be run or answered unexpectedly (typed
/// [`ORIGIN_URL_UNTRUSTED`]).
pub fn resolve(repo: &Path) -> Result<Option<ResolvedOrigin>, String> {
    match git_lines(repo, &["config", "--get-all", "remote.origin.url"])?.0 {
        Some(0) => {}
        Some(1) => return Ok(None),
        code => {
            return Err(format!(
                "{ORIGIN_URL_UNTRUSTED}: git config remote.origin.url exited {code:?}"
            ));
        }
    }
    let list = |args: &[&str]| -> Result<Vec<String>, String> {
        match git_lines(repo, args)? {
            (Some(0), text) => Ok(text.lines().map(str::to_owned).collect()),
            (code, _) => Err(format!(
                "{ORIGIN_URL_UNTRUSTED}: git {} exited {code:?}",
                args.join(" ")
            )),
        }
    };
    Ok(Some(ResolvedOrigin {
        fetch_urls: list(&["remote", "get-url", "--all", "origin"])?,
        push_urls: list(&["remote", "get-url", "--all", "--push", "origin"])?,
    }))
}

/// The production pin directory, under the daemon's data directory.
#[cfg(not(any(test, feature = "test-seam")))]
fn pin_dir() -> PathBuf {
    rsi_common::identity::data_dir().join("origin-pins")
}

/// Verify `repo`'s resolved `origin` against the daemon's pin, recording the
/// pin on the repository's first verification (never for a private sandbox,
/// whose key is a hub the daemon must already have pinned, #7394; see
/// [`repository_identity`]). Returns the resolved URLs the
/// verdict covers (callers that copy a URL use exactly these), `None` when the
/// repository has no `origin` remote.
///
/// A read through any sandbox root never records the pin (hub #7264): with no
/// pin it is refused [`ORIGIN_URL_UNTRUSTED`].
///
/// # Errors
/// [`ORIGIN_URL_UNTRUSTED`]: the resolved fetch or push URL differs from the
/// pin, the pin cannot be read or recorded, a sandbox read finds no pin, or a
/// private sandbox's hub proof fails (fail closed).
pub fn verify(repo: &Path) -> Result<Option<ResolvedOrigin>, String> {
    #[cfg(any(test, feature = "test-seam"))]
    {
        let Some(origin) = resolve(repo)? else {
            return Ok(None);
        };
        let identity = repository_identity(repo)?;
        let dir = TEST_PIN_DIRS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&identity.key)
            .cloned();
        match dir {
            Some(dir) => check_resolved_in(
                &dir,
                &identity.key,
                origin,
                OnMissing::for_verify(&identity),
            )
            .map(Some),
            None => Ok(Some(origin)),
        }
    }
    #[cfg(not(any(test, feature = "test-seam")))]
    verify_in(&pin_dir(), repo)
}

/// [`verify`] against the pins in `dir`.
///
/// # Errors
/// As [`verify`].
pub fn verify_in(dir: &Path, repo: &Path) -> Result<Option<ResolvedOrigin>, String> {
    let Some(origin) = resolve(repo)? else {
        return Ok(None);
    };
    let identity = repository_identity(repo)?;
    check_resolved_in(dir, &identity.key, origin, OnMissing::for_verify(&identity)).map(Some)
}

/// [`verify`] that never records a pin (hub #7187, F2): a repository the
/// daemon has not pinned (at its first sandbox allocation, or by a queue or
/// settlement read) is refused [`ORIGIN_PIN_MISSING`] instead of trusting
/// whatever its shared config resolves to now. Returns the resolved URLs the
/// verdict covers, `None` when the repository has no `origin` remote.
///
/// Under `test-seam` a repository without a registered pin directory is
/// resolved but not pinned, as for [`verify`].
///
/// # Errors
/// [`ORIGIN_PIN_MISSING`] with no pin; otherwise as [`verify`].
pub fn verify_recorded(repo: &Path) -> Result<Option<ResolvedOrigin>, String> {
    #[cfg(any(test, feature = "test-seam"))]
    {
        let Some(origin) = resolve(repo)? else {
            return Ok(None);
        };
        let key = repository_key(repo)?;
        let dir = TEST_PIN_DIRS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        match dir {
            Some(dir) => check_resolved_in(&dir, &key, origin, OnMissing::PinMissing).map(Some),
            None => Ok(Some(origin)),
        }
    }
    #[cfg(not(any(test, feature = "test-seam")))]
    verify_recorded_in(&pin_dir(), repo)
}

/// [`verify_recorded`] against the pins in `dir`.
///
/// # Errors
/// As [`verify_recorded`].
pub fn verify_recorded_in(dir: &Path, repo: &Path) -> Result<Option<ResolvedOrigin>, String> {
    let Some(origin) = resolve(repo)? else {
        return Ok(None);
    };
    let key = repository_key(repo)?;
    check_resolved_in(dir, &key, origin, OnMissing::PinMissing).map(Some)
}

/// What a check does when the repository has no pin yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnMissing {
    /// Record what the repository resolves to now (trust on first use).
    Record,
    /// Refuse [`ORIGIN_PIN_MISSING`] ([`verify_recorded`]).
    PinMissing,
    /// Refuse [`ORIGIN_URL_UNTRUSTED`]: a [`verify`] through a sandbox, whose
    /// config is worker-writable (hub #7264). Typed as untrusted because every
    /// [`verify`] caller classifies its refusals by that code.
    SandboxUntrusted,
}

impl OnMissing {
    const fn for_verify(identity: &RepositoryIdentity) -> Self {
        if identity.may_record {
            Self::Record
        } else {
            Self::SandboxUntrusted
        }
    }
}

/// Verify `origin` against the pin of `key` in `dir`; `on_missing` says what
/// a repository with no pin gets.
fn check_resolved_in(
    dir: &Path,
    key: &str,
    origin: ResolvedOrigin,
    on_missing: OnMissing,
) -> Result<ResolvedOrigin, String> {
    let observed = PinRecord {
        version: PIN_VERSION,
        repository: key.to_owned(),
        fetch_sha256: digest(&origin.fetch_urls),
        push_sha256: digest(&origin.push_urls),
    };
    let path = dir.join(format!("{}.json", file_key(key)));
    let pinned = match (read_pin(&path)?, on_missing) {
        (Some(pinned), _) => pinned,
        (None, OnMissing::Record) => record_pin(dir, &path, &observed)?,
        (None, OnMissing::PinMissing) => {
            return Err(format!(
                "{ORIGIN_PIN_MISSING}: the daemon holds no origin pin for {key} (it pins origin when the repository's first sandbox is allocated); refusing to trust what its shared .git/config resolves to now"
            ));
        }
        (None, OnMissing::SandboxUntrusted) => {
            return Err(format!(
                "{ORIGIN_URL_UNTRUSTED}: the daemon holds no origin pin for {key}, and a read through a sandbox never records one: its config is worker-writable. The daemon pins origin from the hub at the repository's next sandbox allocation"
            ));
        }
    };
    if pinned.repository != observed.repository || pinned.version != PIN_VERSION {
        return Err(format!(
            "{ORIGIN_URL_UNTRUSTED}: the origin pin {} names another repository or format; remove it and the daemon pins origin again at its next read",
            path.display()
        ));
    }
    let mut changed = Vec::new();
    if pinned.fetch_sha256 != observed.fetch_sha256 {
        changed.push("fetch URL (remote.origin.url, url.*.insteadOf)");
    }
    if pinned.push_sha256 != observed.push_sha256 {
        changed.push("push URL (remote.origin.pushurl, remote.origin.url, url.*.pushInsteadOf, url.*.insteadOf)");
    }
    if changed.is_empty() {
        return Ok(origin);
    }
    Err(format!(
        "{ORIGIN_URL_UNTRUSTED}: the origin {} of {key} no longer resolves to the URL the daemon pinned in {}; a worktree may have rewritten the shared .git/config. Refusing to read from or publish to it. Restore the pinned origin URL; if the operator moved origin on purpose, remove the pin file and the next read pins the new URL",
        changed.join(" and "),
        path.display()
    ))
}

fn read_pin(path: &Path) -> Result<Option<PinRecord>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| {
            format!(
                "{ORIGIN_URL_UNTRUSTED}: the origin pin {} is unreadable ({error}); remove it and the daemon pins origin again at its next read",
                path.display()
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "{ORIGIN_URL_UNTRUSTED}: cannot read the origin pin {}: {error}",
            path.display()
        )),
    }
}

/// Record `record` at `path` without ever replacing a pin: written to a unique
/// scratch file, then hard-linked into place (fails if a pin already exists,
/// which is then read and returned instead, so concurrent first reads agree).
fn record_pin(dir: &Path, path: &Path, record: &PinRecord) -> Result<PinRecord, String> {
    let fail = |what: &str, error: std::io::Error| {
        format!(
            "{ORIGIN_URL_UNTRUSTED}: cannot {what} the origin pin {}: {error}",
            path.display()
        )
    };
    std::fs::create_dir_all(dir).map_err(|error| fail("create the directory of", error))?;
    let bytes = serde_json::to_vec(record).map_err(|error| {
        format!("{ORIGIN_URL_UNTRUSTED}: cannot encode the origin pin: {error}")
    })?;
    let scratch = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let written = (|| {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&scratch)?;
        file.write_all(&bytes)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&scratch);
        return Err(fail("write", error));
    }
    let linked = std::fs::hard_link(&scratch, path);
    let _ = std::fs::remove_file(&scratch);
    match linked {
        Ok(()) => Ok(record.clone()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_pin(path)?
            .ok_or_else(|| {
                format!(
                    "{ORIGIN_URL_UNTRUSTED}: the origin pin {} vanished",
                    path.display()
                )
            }),
        Err(error) => Err(fail("record", error)),
    }
}

/// Test seam: the pin directory each opted-in repository (by common
/// directory) is verified against.
#[cfg(any(test, feature = "test-seam"))]
static TEST_PIN_DIRS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, PathBuf>>,
> = std::sync::LazyLock::new(Default::default);

/// Test seam: verify `repo` (every worktree of its repository) against the
/// pins in `dir` from now on, exactly as production verifies every repository
/// against `~/.rsi-seed/origin-pins`.
///
/// # Panics
/// `repo` is not a repository.
#[cfg(any(test, feature = "test-seam"))]
pub fn pin_dir_for_test(repo: &Path, dir: &Path) {
    let key = repository_key(repo).expect("a repository");
    TEST_PIN_DIRS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, dir.to_path_buf());
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://git.example.invalid/acme/repo.git",
            ],
        );
        let pins = dir.path().join("pins");
        (dir, repo, pins)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn first_read_pins_and_an_unchanged_origin_stays_trusted() {
        let (_dir, repo, pins) = fixture();
        let first = verify_in(&pins, &repo).unwrap().unwrap();
        assert_eq!(
            first.fetch_urls,
            vec!["https://git.example.invalid/acme/repo.git".to_owned()]
        );
        assert_eq!(first.push_urls, first.fetch_urls);
        assert_eq!(verify_in(&pins, &repo).unwrap(), Some(first));
        let files: Vec<_> = std::fs::read_dir(&pins).unwrap().collect();
        assert_eq!(files.len(), 1);
        let text = std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
        assert!(text.contains("fetch_sha256"), "{text}");
        assert!(
            !text.contains("git.example.invalid"),
            "only digests are pinned: {text}"
        );
    }

    /// Review of #7187, finding 5: a private sandbox shares its hub's pin (the
    /// hub's pin for its id proves the alternates), so a URL a worker writes
    /// into the sandbox's own config is refused against the project's pin
    /// instead of being recorded as a fresh trust-on-first-use pin.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_private_sandbox_is_keyed_to_its_hubs_pin_7187() {
        let (dir, repo, pins) = fixture();
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        let id = "2c8a9d4e-6b1f-4a73-8e05-9d1b3f7c5a62";
        let sandbox = dir.path().join(id);
        git(
            dir.path(),
            &[
                "clone",
                "-sqn",
                "--",
                repo.to_str().unwrap(),
                sandbox.to_str().unwrap(),
            ],
        );
        git(
            &repo,
            &["update-ref", &format!("refs/seed/sources/{id}"), "HEAD"],
        );
        git(
            &sandbox,
            &[
                "config",
                "remote.origin.url",
                "https://git.example.invalid/acme/repo.git",
            ],
        );
        let pinned = verify_in(&pins, &repo).unwrap().unwrap();
        // The sandbox reads the hub's pin: same URLs trusted, one pin file.
        assert_eq!(verify_in(&pins, &sandbox).unwrap(), Some(pinned));
        assert_eq!(std::fs::read_dir(&pins).unwrap().count(), 1);
        // A worker-written URL is refused, not recorded for the sandbox.
        git(
            &sandbox,
            &["config", "remote.origin.url", "/tmp/attacker.git"],
        );
        let error = verify_in(&pins, &sandbox).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
        assert_eq!(std::fs::read_dir(&pins).unwrap().count(), 1);
    }

    /// Hub #7394: the hub a private sandbox's alternates name is worker-chosen,
    /// so a fake hub built inside the sandbox root with a loose
    /// `refs/seed/sources/<id>` passes the structural pin proof. The origin pin
    /// is still the canonical repository's: the fake hub's key was never pinned
    /// by the daemon, so the sandbox's worker-written URL is refused and no
    /// trust-on-first-use pin is recorded for it. The same holds for a sandbox
    /// that dropped its alternates to key to itself, and for a genuine sandbox
    /// verified before its hub is pinned: a private key never records.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_private_sandbox_never_records_a_pin_for_a_fake_hub_or_itself_7394() {
        let (dir, repo, pins) = fixture();
        let commit = |cwd: &Path| {
            git(
                cwd,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "base",
                ],
            );
        };
        commit(&repo);
        let id = "7e3b1c9a-2d4f-4b6e-8a1c-3f5d7b9e1a20";
        let sandbox = dir.path().join(id);
        git(
            dir.path(),
            &[
                "clone",
                "-sqn",
                "--",
                repo.to_str().unwrap(),
                sandbox.to_str().unwrap(),
            ],
        );
        git(
            &repo,
            &["update-ref", &format!("refs/seed/sources/{id}"), "HEAD"],
        );
        git(
            &sandbox,
            &["config", "remote.origin.url", "/tmp/attacker.git"],
        );
        // The hub is not pinned yet: the sandbox's own URL is not recorded as
        // the hub's pin; refused typed untrusted, as every verify() caller
        // classifies (#7264).
        let error = verify_in(&pins, &sandbox).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
        assert!(!pins.exists() || std::fs::read_dir(&pins).unwrap().count() == 0);
        let pinned = verify_in(&pins, &repo).unwrap().unwrap();
        assert_eq!(std::fs::read_dir(&pins).unwrap().count(), 1);
        // A fake hub in the sandbox root, holding a loose pin for the id; the
        // sandbox's objects are made self-contained first so git still works.
        git(&sandbox, &["repack", "-a", "-d", "-q"]);
        let fake = sandbox.join("h");
        std::fs::create_dir_all(&fake).unwrap();
        git(&fake, &["init", "-q"]);
        commit(&fake);
        git(
            &fake,
            &["update-ref", &format!("refs/seed/sources/{id}"), "HEAD"],
        );
        let alternates = sandbox.join(".git/objects/info/alternates");
        std::fs::write(
            &alternates,
            format!("{}\n", fake.join(".git/objects").display()),
        )
        .unwrap();
        let sandbox_common = std::fs::canonicalize(sandbox.join(".git")).unwrap();
        assert!(
            rsid_core::sandbox_git::private_sandbox_hub_objects(&sandbox_common).is_some(),
            "the structural proof alone accepts the fake hub"
        );
        let error = verify_in(&pins, &sandbox).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
        assert_eq!(std::fs::read_dir(&pins).unwrap().count(), 1);
        // No alternates at all: the sandbox keys to itself and is refused too.
        std::fs::remove_file(&alternates).unwrap();
        let error = verify_in(&pins, &sandbox).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
        assert_eq!(std::fs::read_dir(&pins).unwrap().count(), 1);
        // The canonical repository itself keeps its pin and its trust.
        assert_eq!(verify_in(&pins, &repo).unwrap(), Some(pinned));
    }

    /// Hub #7264 fixture: `repo` with one commit, and a private sandbox of it
    /// (a shared clone in the UUID-named directory `id`, whose alternates name
    /// the hub's objects) whose worker set `url` as its own origin; with
    /// `pinned`, the hub holds the daemon's `refs/seed/sources/<id>` for it.
    fn private_sandbox(dir: &Path, repo: &Path, id: &str, url: &str, pinned: bool) -> PathBuf {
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
                "base",
            ],
        );
        let sandbox = dir.join(id);
        git(
            dir,
            &[
                "clone",
                "-sqn",
                "--",
                repo.to_str().unwrap(),
                sandbox.to_str().unwrap(),
            ],
        );
        if pinned {
            git(
                repo,
                &["update-ref", &format!("refs/seed/sources/{id}"), "HEAD"],
            );
        }
        git(&sandbox, &["config", "remote.origin.url", url]);
        sandbox
    }

    fn pin_count(pins: &Path) -> usize {
        std::fs::read_dir(pins).map_or(0, Iterator::count)
    }

    /// Hub #7264 (hostile): a worker breaks its private sandbox's hub proof
    /// (removes the alternates file, adds a second line, or the hub holds no
    /// pin for its id) and writes its own origin URL. The read is refused
    /// typed `origin_url_untrusted` instead of falling back to the sandbox's
    /// own `.git` as the key, and no pin file is written, by `verify` (which
    /// records on first use) or by `verify_recorded`.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_private_sandbox_whose_hub_proof_fails_is_refused_and_records_nothing_7264() {
        let attacker = "/tmp/attacker.git";
        let breaks: [(&str, fn(&Path)); 3] = [
            ("alternates removed", |sandbox| {
                std::fs::remove_file(sandbox.join(".git/objects/info/alternates")).unwrap();
            }),
            ("second alternates line", |sandbox| {
                let path = sandbox.join(".git/objects/info/alternates");
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, format!("{text}{}\n", sandbox.display())).unwrap();
            }),
            ("no hub pin for the id", |_| {}),
        ];
        for (case, break_proof) in breaks {
            let (dir, repo, pins) = fixture();
            let pinned = case != "no hub pin for the id";
            let id = "7264a9d4-6b1f-4a73-8e05-9d1b3f7c5a62";
            let sandbox = private_sandbox(dir.path(), &repo, id, attacker, pinned);
            break_proof(&sandbox);
            for error in [
                verify_in(&pins, &sandbox).unwrap_err(),
                verify_recorded_in(&pins, &sandbox).unwrap_err(),
            ] {
                assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{case}: {error}");
                assert!(error.contains("hub proof failed"), "{case}: {error}");
                assert!(!error.contains("attacker"), "no URL is echoed: {error}");
            }
            assert_eq!(pin_count(&pins), 0, "{case}: no pin file is written");
            // The hub's own pin, once recorded, is not replaced by the read.
            let hub = verify_in(&pins, &repo).unwrap().unwrap();
            assert!(verify_in(&pins, &sandbox).is_err(), "{case}");
            assert_eq!(pin_count(&pins), 1, "{case}");
            assert_eq!(verify_in(&pins, &repo).unwrap(), Some(hub), "{case}");
        }
    }

    /// Hub #7264 (hostile): a private sandbox with an intact hub proof, read
    /// before the hub was pinned. `verify` would have recorded the project's
    /// pin from the worker's own `.git/config`; it refuses instead, typed, and
    /// writes nothing. The hub's own read then pins the hub's URL, against
    /// which the worker's URL stays refused.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_sandbox_read_never_records_a_pin_from_worker_written_config_7264() {
        let (dir, repo, pins) = fixture();
        let id = "7264b9d4-6b1f-4a73-8e05-9d1b3f7c5a62";
        let sandbox = private_sandbox(dir.path(), &repo, id, "/tmp/attacker.git", true);
        let error = verify_in(&pins, &sandbox).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
        assert!(error.contains("never records"), "{error}");
        let error = verify_recorded_in(&pins, &sandbox).unwrap_err();
        assert!(error.starts_with(ORIGIN_PIN_MISSING), "{error}");
        assert_eq!(pin_count(&pins), 0, "a sandbox read records no pin");
        verify_in(&pins, &repo).unwrap().unwrap();
        assert_eq!(pin_count(&pins), 1);
        assert!(
            verify_in(&pins, &sandbox)
                .unwrap_err()
                .starts_with(ORIGIN_URL_UNTRUSTED)
        );
        git(
            &sandbox,
            &[
                "config",
                "remote.origin.url",
                "https://git.example.invalid/acme/repo.git",
            ],
        );
        assert!(verify_in(&pins, &sandbox).unwrap().is_some());
        assert_eq!(pin_count(&pins), 1);
    }

    /// Hub #7264 (hostile): the worker redirects git away from its sandbox's
    /// own `.git` (a `commondir` file naming a repository it made), so the
    /// common directory no longer looks like a private sandbox. The read is
    /// still through a sandbox root, so it records nothing; and a linked
    /// sandbox (a UUID-named worktree of the hub) never records the hub's pin
    /// from the shared or per-worktree config either.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_redirected_or_linked_sandbox_read_records_nothing_7264() {
        let (dir, repo, pins) = fixture();
        let id = "7264c9d4-6b1f-4a73-8e05-9d1b3f7c5a62";
        let sandbox = private_sandbox(dir.path(), &repo, id, "/tmp/attacker.git", true);
        let fake = sandbox.join("fake.git");
        git(&sandbox, &["init", "-q", "--bare", fake.to_str().unwrap()]);
        git(&fake, &["config", "remote.origin.url", "/tmp/attacker.git"]);
        std::fs::write(
            sandbox.join(".git/commondir"),
            format!("{}\n", fake.display()),
        )
        .unwrap();
        let error = verify_in(&pins, &sandbox).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
        assert_eq!(pin_count(&pins), 0, "a redirected sandbox records no pin");

        let linked_id = "7264d9d4-6b1f-4a73-8e05-9d1b3f7c5a62";
        let linked = dir.path().join(linked_id);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                linked.to_str().unwrap(),
            ],
        );
        let error = verify_in(&pins, &linked).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
        assert_eq!(pin_count(&pins), 0, "a linked sandbox records no pin");
        verify_in(&pins, &repo).unwrap().unwrap();
        assert!(verify_in(&pins, &linked).unwrap().is_some());
        assert_eq!(pin_count(&pins), 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_rewritten_url_is_refused() {
        let (_dir, repo, pins) = fixture();
        verify_in(&pins, &repo).unwrap();
        git(&repo, &["remote", "set-url", "origin", "/tmp/attacker.git"]);
        let error = verify_in(&pins, &repo).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
        assert!(error.contains("fetch URL"), "{error}");
        assert!(!error.contains("attacker"), "no URL is echoed: {error}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn an_insteadof_rewrite_is_refused() {
        let (_dir, repo, pins) = fixture();
        verify_in(&pins, &repo).unwrap();
        git(
            &repo,
            &[
                "config",
                "url./tmp/attacker/.insteadOf",
                "https://git.example.invalid/",
            ],
        );
        let error = verify_in(&pins, &repo).unwrap_err();
        assert!(error.starts_with(ORIGIN_URL_UNTRUSTED), "{error}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_push_only_rewrite_is_refused() {
        let (_dir, repo, pins) = fixture();
        verify_in(&pins, &repo).unwrap();
        git(
            &repo,
            &[
                "config",
                "url./tmp/attacker/.pushInsteadOf",
                "https://git.example.invalid/",
            ],
        );
        let error = verify_in(&pins, &repo).unwrap_err();
        assert!(error.contains("push URL"), "{error}");
        assert!(!error.contains("fetch URL"), "{error}");
        git(
            &repo,
            &["config", "--unset-all", "url./tmp/attacker/.pushInsteadOf"],
        );
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "--add",
                "--push",
                "origin",
                "/tmp/attacker.git",
            ],
        );
        assert!(verify_in(&pins, &repo).unwrap_err().contains("push URL"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_linked_worktree_shares_its_repository_pin() {
        let (dir, repo, pins) = fixture();
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        let linked = dir.path().join("sandbox");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sandbox",
                linked.to_str().unwrap(),
            ],
        );
        verify_in(&pins, &repo).unwrap();
        // The sandbox writes the shared config; the operator checkout refuses too.
        git(
            &linked,
            &["remote", "set-url", "origin", "/tmp/attacker.git"],
        );
        assert!(
            verify_in(&pins, &linked)
                .unwrap_err()
                .starts_with(ORIGIN_URL_UNTRUSTED)
        );
        assert!(
            verify_in(&pins, &repo)
                .unwrap_err()
                .starts_with(ORIGIN_URL_UNTRUSTED)
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn no_origin_has_nothing_to_pin_and_a_corrupt_pin_fails_closed() {
        let (_dir, repo, pins) = fixture();
        verify_in(&pins, &repo).unwrap();
        let pin = std::fs::read_dir(&pins)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(&pin, b"{").unwrap();
        assert!(verify_in(&pins, &repo).unwrap_err().contains("unreadable"));
        git(&repo, &["remote", "remove", "origin"]);
        assert_eq!(verify_in(&pins, &repo).unwrap(), None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn an_unregistered_test_repository_is_resolved_but_not_pinned() {
        let (_dir, repo, pins) = fixture();
        assert!(verify(&repo).unwrap().is_some());
        git(
            &repo,
            &["remote", "set-url", "origin", "/tmp/elsewhere.git"],
        );
        assert!(verify(&repo).is_ok());
        pin_dir_for_test(&repo, &pins);
        verify(&repo).unwrap();
        git(&repo, &["remote", "set-url", "origin", "/tmp/attacker.git"]);
        assert!(verify(&repo).unwrap_err().starts_with(ORIGIN_URL_UNTRUSTED));
    }

    /// Hub #6208: settlement's reads of `origin` (the default branch listing
    /// and fetch, the settlement target listing, the published fast-forward
    /// proof) refuse a rewritten origin typed, and the normal path is
    /// unchanged.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_origin_reads_refuse_a_rewritten_origin() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        std::fs::create_dir(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        git(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        git(&seed, &["branch", "rolling"]);
        git(dir.path(), &["clone", "-q", "--bare", "seed", "origin.git"]);
        git(
            dir.path(),
            &["clone", "-q", "--bare", "seed", "attacker.git"],
        );
        git(dir.path(), &["clone", "-q", "origin.git", "checkout"]);
        let checkout = dir.path().join("checkout");
        let (origin_url, attacker_url) = (
            dir.path().join("origin.git").display().to_string(),
            dir.path().join("attacker.git").display().to_string(),
        );
        pin_dir_for_test(&checkout, &dir.path().join("pins"));
        let fetch = || super::super::fetch_origin_default_branch_locked(&checkout);
        let tip = fetch().unwrap().expect("origin names main");
        assert!(
            super::super::origin_advertises_branch_locked(&checkout, "refs/heads/main").unwrap()
        );
        assert_eq!(
            super::super::fetch_published_rolling_tip(&checkout).unwrap(),
            tip
        );
        let insteadof = format!("url.{attacker_url}.insteadOf");
        for rewrite in [
            ["remote", "set-url", "origin", attacker_url.as_str()].as_slice(),
            ["config", insteadof.as_str(), origin_url.as_str()].as_slice(),
        ] {
            git(&checkout, rewrite);
            let untrusted = |error: crate::error::DaemonError| {
                let text = error.to_string();
                assert!(text.contains(ORIGIN_URL_UNTRUSTED), "{rewrite:?}: {text}");
            };
            untrusted(fetch().unwrap_err());
            untrusted(
                super::super::origin_advertises_branch_locked(&checkout, "refs/heads/main")
                    .unwrap_err(),
            );
            untrusted(super::super::fetch_published_rolling_tip(&checkout).unwrap_err());
            git(&checkout, &["remote", "set-url", "origin", &origin_url]);
            let _ = std::process::Command::new("git")
                .args(["config", "--remove-section", &format!("url.{attacker_url}")])
                .current_dir(&checkout)
                .stderr(std::process::Stdio::null())
                .status();
            assert_eq!(fetch().unwrap(), Some(tip.clone()), "{rewrite:?}");
        }
    }
}
