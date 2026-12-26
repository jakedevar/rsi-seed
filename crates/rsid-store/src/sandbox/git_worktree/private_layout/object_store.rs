//! #9537. Store operations for a daemon that confines each half separately.
//! Only full object names cross out of the donor. No persistent donor refs,
//! alternates, locks or configuration are needed in the bare repository.

use super::super::{CaptureSink, PackPipe, ProcessLimits, git_command, run_with_pack_pipe};
use super::{
    fenced_ingest::BASE_LIST_BYTES, git_in, harden_command, is_full_object_id, run_git_text,
    snapshot,
};
use crate::error::{DaemonError, Result};
use std::io::{PipeReader, PipeWriter};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

type Resolve = fn(&Path, &Path) -> Result<Option<PathBuf>>;
static RESOLVE: OnceLock<Resolve> = OnceLock::new();

/// Resolve only from a daemon domain bound to the sandbox and common
/// directory. The canary has no such domain and keeps its disposable pack.
pub fn install_resolver(resolve: Resolve) -> bool {
    RESOLVE.set(resolve).is_ok()
}

pub(super) fn for_snapshot(root: &Path, donor: &Path) -> Result<Option<PathBuf>> {
    RESOLVE
        .get()
        .map_or(Ok(None), |resolve| resolve(root, donor))
}

fn error(why: &str) -> DaemonError {
    DaemonError::Process(format!("repository object store: {why}"))
}

pub(super) fn alternate(objects: &Path) -> Result<String> {
    let name = objects
        .to_str()
        .filter(|name| objects.is_absolute() && !name.contains(['\r', '\n']))
        .ok_or_else(|| error("invalid alternate path"))?;
    Ok(format!("{name}\n"))
}

pub(super) fn matches_store(root: &Path, donor: &Path) -> bool {
    let Ok(Some(store)) = for_snapshot(root, donor) else {
        return false;
    };
    let Ok(expected) = alternate(&store) else {
        return false;
    };
    rsid_core::bounded_read::read_text_bounded_beneath(
        root,
        Path::new(".git/objects/info/alternates"),
        16 * 1024,
    )
    .is_ok_and(|actual| actual == expected)
}

/// Separate even identically named replacements of the common directory.
/// Linked worktrees of the same repository share this identity.
pub fn key(common: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(common)?;
    if !meta.is_dir() || std::fs::canonicalize(common)? != common {
        return Err(error("noncanonical common directory"));
    }
    framed_key(common, meta.dev(), meta.ino(), meta.created().ok())
}

fn framed_key(
    common: &Path,
    dev: u64,
    ino: u64,
    birth: Option<std::time::SystemTime>,
) -> Result<String> {
    // Without birth time we cannot distinguish inode reuse. A changing
    // ctime would also strand borrowers after ordinary commits. Fail closed
    // instead of accepting a weaker identity or writing into the donor.
    // #9624: reject zero-epoch sentinel (0s + 0ns) alongside missing birth time.
    let birth = birth
        .filter(|&stamp| stamp != std::time::UNIX_EPOCH)
        .ok_or_else(|| error("repository filesystem must expose directory birth time"))?;
    let bytes = common.as_os_str().as_encoded_bytes();
    let mut digest = blake3::Hasher::new_derive_key("seedd repository store identity v2");
    digest.update(&(bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
    digest.update(&dev.to_le_bytes());
    digest.update(&ino.to_le_bytes());
    digest.update(&[1]); // identity source: birth time present
    let nanos = match birth.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    digest.update(&nanos.to_le_bytes());
    Ok(digest.finalize().to_hex().to_string())
}

/// A bounded list of input revisions selected by the allocator, never
/// obtained from a session's git metadata.
pub struct Tips {
    names: String,
    format: &'static str,
}

impl Tips {
    pub fn read(origin: &Path, common: &Path) -> Result<Self> {
        if super::super::repository_identity_path(origin)? != common {
            return Err(error("repository identity changed"));
        }
        let head = run_git_text(
            origin,
            &["rev-parse", "--verify", "HEAD^{commit}"],
            "snapshot HEAD",
        )?;
        if !is_full_object_id(&head) {
            return Err(error("invalid source commit"));
        }
        let (names, _) = snapshot::refs(origin, "session", &head)?;
        Ok(Self {
            names,
            format: if head.len() == 64 { "sha256" } else { "sha1" },
        })
    }

    /// The caller publishes the initialized directory only after success.
    pub fn init(&self, empty: &Path) -> Result<()> {
        git_in(
            empty,
            &[
                "init",
                "-q",
                "--bare",
                &format!("--object-format={}", self.format),
                ".",
            ],
        )
    }

    /// Query only the store. Every admitted tip includes its graph, so it
    /// is also a safe negative revision for pack-objects.
    fn check(bare: &Path, names: &str) -> Result<String> {
        snapshot::run(
            bare,
            &["cat-file", "--batch-check=%(objectname)"],
            Some(names),
            None,
        )
    }

    /// A moved branch no longer names yesterday's tip. Remember the last
    /// verified set in a bounded process cache. Hints confer no authority:
    /// recheck in this bare repo, including after an interrupted import.
    /// On eviction or restart we still exclude all present current refs.
    pub fn plan(&self, bare: &Path) -> Result<Option<Pack>> {
        use std::collections::{BTreeSet, VecDeque};
        use std::sync::{Arc, Mutex};
        type Recent = VecDeque<(PathBuf, Arc<str>)>;
        static RECENT: Mutex<Recent> = Mutex::new(VecDeque::new());
        let answer = Self::check(bare, &self.names)?;
        let previous = {
            let mut recent = RECENT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if answer == self.names {
                recent.retain(|(key, _)| key != bare);
                recent.push_front((bare.to_owned(), Arc::from(self.names.as_str())));
                while recent.len() > 64
                    || recent.iter().map(|(_, ids)| ids.len()).sum::<usize>() > BASE_LIST_BYTES
                {
                    recent.pop_back();
                }
                return Ok(None);
            }
            recent
                .iter()
                .find(|(key, _)| key == bare)
                .map(|(_, ids)| ids.clone())
        };
        let mut revisions = String::new();
        let mut exclude = BTreeSet::new();
        let mut lines = answer.lines();
        for id in self.names.lines() {
            match lines.next() {
                Some(line) if line == id => {
                    exclude.insert(id);
                }
                Some(line) if line.strip_suffix(" missing") == Some(id) => {
                    revisions.push_str(id);
                    revisions.push('\n');
                }
                _ => return Err(error("invalid store tip response")),
            }
        }
        if revisions.is_empty() || lines.next().is_some() {
            return Err(error("incomplete store tip response"));
        }
        if let Some(ids) = &previous {
            // A partial or stale hint can always be ignored.
            if Self::check(bare, ids)? == **ids {
                exclude.extend(ids.lines());
            }
        }
        for id in exclude {
            revisions.push('^');
            revisions.push_str(id);
            revisions.push('\n');
        }
        Ok(Some(Pack(revisions)))
    }
}

pub struct Pack(String);

impl Pack {
    /// Use the seed's clean configuration, the donor as primary object
    /// directory, and the verified store as an alternate. --local omits
    /// objects in alternate packs even when the donor also holds them.
    pub fn send(&self, bare: &Path, donor: &Path, pipe: PipeWriter) -> Result<()> {
        let mut command = git_command();
        command
            .current_dir(bare)
            .env("GIT_OBJECT_DIRECTORY", donor)
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                std::env::join_paths([bare.join("objects")])
                    .map_err(|_| error("store path contains a path-list separator"))?,
            )
            .args([
                "pack-objects",
                "--stdout",
                "--revs",
                "--local",
                "--threads=1",
                "--no-progress",
            ]);
        transfer(
            &mut command,
            "pack-objects",
            Some(self.0.as_bytes()),
            PackPipe::Send(pipe),
        )
    }
}

/// Never give this command a donor alternate. Strict receipt verifies hashes,
/// delta bases and object structure. Closure relies on the producer's reachability
/// walk, excluding only previously admitted history, and the final tip check.
pub fn receive(bare: &Path, pipe: PipeReader) -> Result<()> {
    let mut command = git_command();
    command.current_dir(bare).args([
        "index-pack",
        "--stdin",
        // Override only these historical diagnostics. Strict mode still
        // promotes dangerous tree entries (including hasDotgit). Make
        // even the normally informational gitmodulesParse fatal.
        concat!(
            "--strict=zeroPaddedFilemode=warn,missingTaggerEntry=warn,",
            "badTimezone=warn,gitmodulesParse=error,gitattributesSymlink=error"
        ),
        "--threads=1",
    ]);
    transfer(&mut command, "index-pack", None, PackPipe::Receive(pipe))
}

fn transfer(
    command: &mut std::process::Command,
    label: &str,
    input: Option<&[u8]>,
    pipe: PackPipe,
) -> Result<()> {
    harden_command(command);
    let limits = ProcessLimits {
        // Not an allocation command. The caller detaches the preparation
        // after a short wait, before making a sandbox.
        execution_timeout: std::time::Duration::from_secs(6 * 60 * 60),
        stderr_tail: true,
        // Current and previous bounded lists plus one caret per exclusion.
        max_stdin_bytes: 3 * BASE_LIST_BYTES,
        ..ProcessLimits::default()
    };
    let output = run_with_pack_pipe(
        command,
        input,
        label,
        limits,
        &mut CaptureSink::default(),
        Some(pipe),
    )?;
    if !output.status.success() {
        return Err(error(&format!(
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_requires_birth_time_and_distinguishes_reuse() {
        use std::time::{Duration, UNIX_EPOCH};
        let path = Path::new("/repo/.git");
        let missing_err = framed_key(path, 1, 2, None).unwrap_err().to_string();
        // #9624: zero-epoch sentinel must fail closed identically to missing birth time.
        let zero_epoch_err = framed_key(path, 1, 2, Some(UNIX_EPOCH))
            .unwrap_err()
            .to_string();
        assert_eq!(missing_err, zero_epoch_err);
        assert!(
            zero_epoch_err.contains("repository filesystem must expose directory birth time"),
            "{zero_epoch_err}"
        );
        let before = UNIX_EPOCH - Duration::from_nanos(1);
        let after = UNIX_EPOCH + Duration::from_nanos(1);
        let old = framed_key(path, 1, 2, Some(before)).unwrap();
        let new = framed_key(path, 1, 2, Some(after)).unwrap();
        assert_eq!(old.len(), 64);
        assert_eq!(new.len(), 64);
        assert_ne!(old, new);
        assert_ne!(old, framed_key(path, 1, 3, Some(before)).unwrap());
        assert_ne!(
            old,
            framed_key(Path::new("/other/.git"), 1, 2, Some(before)).unwrap()
        );
    }

    fn transfer_pack(pack: Pack, bare: &Path, common: &Path) {
        let (reader, writer) = std::io::pipe().unwrap();
        std::thread::scope(|scope| {
            let receiver = scope.spawn(|| receive(bare, reader));
            let sent = pack.send(bare, &common.join("objects"), writer);
            receiver.join().unwrap().unwrap();
            sent.unwrap();
        });
    }

    #[test]
    fn incremental_walk_excludes_present_and_moved_tips() {
        use std::fmt::Write;
        use std::time::Instant;
        let source = tempfile::tempdir().unwrap();
        let origin = source.path();
        let common = origin.join(".git");
        git_in(origin, &["init", "-q", "-b", "main"]).unwrap();
        let mut input = String::new();
        let count = 60000;
        for i in 1..=count {
            writeln!(input, "commit refs/heads/main\nmark :{i}\ncommitter Test <t@test.invalid> {} +0000\ndata 1\nx", 1600000000 + i).unwrap();
        }
        for i in 1..=512 {
            writeln!(input, "reset refs/heads/topic-{i}\nfrom :{}\n", count - i).unwrap();
        }
        snapshot::run(origin, &["fast-import", "--quiet"], Some(&input), None).unwrap();
        let old = Tips::read(origin, &common).unwrap();
        let moved = run_git_text(origin, &["rev-parse", "HEAD"], "old").unwrap();
        let stores = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        for store in &stores {
            let bare = store.path();
            old.init(bare).unwrap();
            transfer_pack(old.plan(bare).unwrap().unwrap(), bare, &common);
            assert!(old.plan(bare).unwrap().is_none());
        }
        git_in(
            origin,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@test.invalid",
                "commit",
                "-qm",
                "advance",
                "--allow-empty",
            ],
        )
        .unwrap();
        for (i, store) in stores.iter().enumerate() {
            let bare = store.path();
            let start = Instant::now();
            let tips = Tips::read(origin, &common).unwrap();
            let pack = if i == 0 {
                assert_ne!(Tips::check(bare, &tips.names).unwrap(), tips.names);
                Pack(tips.names.clone())
            } else {
                let pack = tips.plan(bare).unwrap().unwrap();
                assert!(
                    pack.0
                        .lines()
                        .any(|id| id.strip_prefix('^') == Some(&moved))
                );
                assert_eq!(pack.0.lines().filter(|id| id.starts_with('^')).count(), 513);
                pack
            };
            transfer_pack(pack, bare, &common);
            assert!(tips.plan(bare).unwrap().is_none());
            std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!(
                    "incremental {count} commits 513 branches excluded={} {:?}\n",
                    i == 1,
                    start.elapsed()
                ),
            )
            .unwrap();
            git_in(bare, &["fsck", "--full", "--no-dangling"]).unwrap();
        }
    }
}
