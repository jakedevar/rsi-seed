//! A store has no worker-writable control files. Its identity is computed
//! from the same real common directory that the repository rules name.
//! The filesystem lock dies with the daemon. There is no durable "ready"
//! bit: after a crash we ask the verified packs for the desired objects.

use super::{
    DOMAIN, Domain, Repository, Rules, SEED_HOME, TEMPLATES, Unconfinable, WriteRights,
    private_directory, sync_scope,
};
use rsid_core::error::{DaemonError, Result};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rsid_leaf::worker_fs_isolation::landlock::{bind_object_store, reserve_object_stores};
use rsid_store::sandbox::git_worktree::private_layout::object_store::{self, Tips};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const STORES: &str = "object-stores";

pub(super) struct Binding {
    root: PathBuf,
    donor: PathBuf,
    objects: PathBuf,
    // #9624: linked-worktree `.git` gitfile and per-worktree git_dir, re-verified in bind_worker.
    gitfile: Option<PathBuf>,
    git_dir: PathBuf,
}

fn directory(path: &Path) -> std::result::Result<(), String> {
    private_directory(path, false)?;
    if fs::canonicalize(path).map_err(|e| e.to_string())? != path
        || fs::metadata(path)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o077
            != 0
    {
        return Err(format!(
            "{} must be a private, real directory",
            path.display()
        ));
    }
    Ok(())
}

pub(super) fn install(home: &Path) -> std::result::Result<(), String> {
    let base = home.join(STORES);
    directory(&base)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if !reserve_object_stores(&base) || !object_store::install_resolver(resolve) {
            return Err("object store bindings were already installed".into());
        }
        Ok(())
    }
    // #1613: name the platform rather than claim a second install.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (base, resolve as fn(&Path, &Path) -> Result<Option<PathBuf>>);
        Err(format!(
            "{}: worker object-store bindings need Linux Landlock or macOS Seatbelt (this OS: {})",
            rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
            std::env::consts::OS
        ))
    }
}

fn resolve(root: &Path, donor: &Path) -> Result<Option<PathBuf>> {
    DOMAIN
        .try_with(|domain| match &domain.store {
            Some(binding) if binding.root == root && binding.donor == donor => {
                Ok(Some(binding.objects.clone()))
            }
            _ => Err(DaemonError::Process(
                "snapshot outside its repository store domain".into(),
            )),
        })
        .unwrap_or(Ok(None)) // unscoped canary, confined to its own scratch
}

fn location(repository: &Repository) -> Result<PathBuf> {
    location_for_common(&repository.common)
}

fn location_for_common(common: &Path) -> Result<PathBuf> {
    let home = SEED_HOME
        .get()
        .ok_or_else(|| DaemonError::Process("no seed home".into()))?;
    Ok(home.join(STORES).join(object_store::key(common)?))
}

fn confirm_identity(origin: &Path, expected: &Path) -> Result<()> {
    let now = Repository::of(origin)
        .map_err(denied)?
        .ok_or_else(|| DaemonError::Process("launch repository disappeared".into()))?;
    if location(&now)? != expected {
        return Err(DaemonError::Process(
            "repository changed during store preparation".into(),
        ));
    }
    Ok(())
}

fn check(bare: &Path) -> std::result::Result<(), String> {
    let objects = bare.join("objects");
    for path in [bare, &objects, &objects.join("pack")] {
        if fs::canonicalize(path).as_deref().ok() != Some(path) || !path.is_dir() {
            return Err(format!("invalid store directory {}", path.display()));
        }
    }
    rsid_core::sandbox_git::refuse_symlinked_object_store(bare)?;
    for name in [
        "commondir",
        "shallow",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        if !matches!(fs::symlink_metadata(bare.join(name)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(format!("unexpected {name} in repository store"));
        }
    }
    Ok(())
}

pub(super) fn borrow(
    mut rules: Rules,
    repository: &Repository,
    root: &Path,
    what: String,
) -> std::result::Result<Arc<Domain>, Unconfinable> {
    let bare = location(repository)
        .map_err(|e| Unconfinable(e.to_string()))?
        .join("repo");
    // Existing #9533 snapshots may predate their store. The fresh launch
    // path additionally requires the exact store it just synchronized.
    if !bare.try_exists().map_err(|e| Unconfinable(e.to_string()))? {
        return rules.build(what);
    }
    check(&bare).map_err(Unconfinable)?;
    let objects = bare.join("objects");
    rules.add(&objects, WriteRights::None)?;
    let mut domain = rules.build(what)?;
    Arc::get_mut(&mut domain).expect("new domain").store = Some(Binding {
        root: root.to_owned(),
        donor: repository.common.join("objects"),
        objects,
        // #9624: capture exact gitfile and per-worktree git_dir for post-custody re-verification.
        gitfile: repository.gitfile.clone(),
        git_dir: repository.git_dir.clone(),
    });
    Ok(domain)
}

impl Domain {
    pub fn objects(&self) -> Option<&Path> {
        self.store.as_ref().map(|store| store.objects.as_path())
    }

    pub fn bind_worker(&self, root: &Path) -> Result<()> {
        if let Some(binding) = &self.store {
            // #9624: verify exact regular `.git` gitfile and per-worktree git_dir without ancestor fallback.
            let gitfile_mismatch = match binding.gitfile.as_deref() {
                Some(gf) => {
                    !fs::symlink_metadata(gf).is_ok_and(|meta| meta.file_type().is_file())
                        || !gf.parent().is_some_and(|top| {
                            matches!(
                                Repository::of(top),
                                Ok(Some(repo))
                                    if repo.gitfile.as_deref() == Some(gf)
                                        && repo.git_dir == binding.git_dir
                                        && repo.common.join("objects") == binding.donor
                            )
                        })
                }
                None => false,
            };
            if root != binding.root
                || gitfile_mismatch
                || binding.objects
                    != location_for_common(binding.donor.parent().expect("common directory"))?
                        .join("repo/objects")
                || !bind_object_store(root, &binding.objects)
            {
                return Err(DaemonError::Process(
                    "worker store binding does not match custody".into(),
                ));
            }
        }
        Ok(())
    }
}

fn denied(e: Unconfinable) -> DaemonError {
    DaemonError::Process(e.to_string())
}

/// A small foreground budget. Dropping the join handle detaches the
/// blocking task; the lock and both fenced children remain with that task.
pub async fn prepare(origin: &Path) -> Result<Option<PathBuf>> {
    let origin = origin.to_owned();
    let task = tokio::task::spawn_blocking(move || {
        let result = sync(&origin);
        if let Err(error) = &result {
            tracing::warn!(%error, origin = %origin.display(), "repository store preparation failed");
        }
        result
    });
    match tokio::time::timeout(Duration::from_secs(5), task).await {
        Ok(joined) => {
            joined.map_err(|e| DaemonError::Process(format!("store preparation: {e}")))?
        }
        Err(_) => Ok(None),
    }
}

fn bare_domain(rules: Rules, cwd: &Path, phase: &str) -> Result<Arc<Domain>> {
    let mut domain = rules.build(phase.into()).map_err(denied)?;
    Arc::get_mut(&mut domain).expect("new domain").bare_cwd = Some(cwd.to_owned());
    #[cfg(test)]
    super::check_domain_execution(&domain);
    Ok(domain)
}

fn sync(origin: &Path) -> Result<Option<PathBuf>> {
    let start = Instant::now();
    super::require().map_err(denied)?;
    let repository = Repository::of(origin)
        .map_err(denied)?
        .ok_or_else(|| DaemonError::Process("launch repository disappeared".into()))?;
    let mut read = Rules::system().map_err(denied)?;
    read.repository(&repository, WriteRights::None)
        .map_err(denied)?;
    let dir = location(&repository)?;
    directory(&dir).map_err(DaemonError::Process)?;
    let lock = fs::File::open(&dir)?;
    // Contention does not imply missing objects. Like existing borrowers,
    // a reader sees only the atomically published repo and indexed packs.
    // The directory lock remains mandatory for both write paths.
    let writer = match lock.try_lock() {
        Ok(()) => true,
        Err(fs::TryLockError::WouldBlock) => false,
        Err(fs::TryLockError::Error(e)) => return Err(e.into()),
    };
    let read = read.build("reading snapshot tips".into()).map_err(denied)?;
    #[cfg(test)]
    super::check_domain_execution(&read);
    let tips = sync_scope(read, || Tips::read(origin, &repository.common))?;
    let bare = dir.join("repo");
    if !bare.try_exists()? {
        if !writer {
            return Ok(None);
        }
        // A killed init can leave config.lock. Publish only a complete
        // directory, so a retry never reuses an interrupted initialization.
        let fresh = dir.join(format!("init-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&fresh)?;
        let mut init = Rules::system().map_err(denied)?;
        init.add(&fresh, WriteRights::All).map_err(denied)?;
        init.add(
            TEMPLATES
                .get()
                .ok_or_else(|| DaemonError::Process("no templates".into()))?,
            WriteRights::None,
        )
        .map_err(denied)?;
        sync_scope(
            bare_domain(init, &fresh, "initializing a repository store")?,
            || tips.init(&fresh),
        )?;
        check(&fresh).map_err(DaemonError::Process)?;
        fs::rename(fresh, &bare)?;
    }
    check(&bare).map_err(DaemonError::Process)?;
    let mut verify = Rules::system().map_err(denied)?;
    verify.add(&bare, WriteRights::None).map_err(denied)?;
    let verify = bare_domain(verify, &bare, "checking repository store tips")?;
    let objects = bare.join("objects");
    if let Some(pack) = sync_scope(verify.clone(), || tips.plan(&bare))? {
        if !writer {
            return Ok(None);
        }
        let donor = repository.common.join("objects");
        if fs::canonicalize(&donor)? != donor {
            return Err(DaemonError::Process("redirected donor objects".into()));
        }
        let mut send = Rules::system().map_err(denied)?;
        send.add(&donor, WriteRights::None).map_err(denied)?;
        send.add(&bare, WriteRights::None).map_err(denied)?;
        let send = bare_domain(send, &bare, "packing from the read-only donor")?;
        let mut receive = Rules::system().map_err(denied)?;
        receive.add(&bare, WriteRights::None).map_err(denied)?;
        receive
            .add(&objects.join("pack"), WriteRights::PlainFiles)
            .map_err(denied)?;
        let receive = bare_domain(receive, &bare, "validating a repository pack")?;
        // The sender's rules now pin the directory it can read. Recheck
        // before transferring anything, then again before returning ready.
        confirm_identity(origin, &dir)?;
        let (reader, writer) = std::io::pipe()?;
        std::thread::scope(|scope| -> Result<()> {
            let destination = &bare;
            let receiver = std::thread::Builder::new().spawn_scoped(scope, move || {
                sync_scope(receive, || object_store::receive(destination, reader))
            })?;
            let sent = sync_scope(send, || pack.send(&bare, &donor, writer));
            let received = receiver
                .join()
                .map_err(|_| DaemonError::Process("store writer panicked".into()))?;
            received?;
            sent
        })?;
        if sync_scope(verify, || tips.plan(&bare))?.is_some() {
            return Err(DaemonError::Process(
                "verified store lacks a requested tip".into(),
            ));
        }
        tracing::info!(origin = %origin.display(), elapsed_ms = start.elapsed().as_millis(), "repository store synchronized");
    }
    confirm_identity(origin, &dir)?;
    Ok(Some(objects))
}

// #1613: no fence on this OS, so no store binding is ever granted (install already refused).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn bind_object_store(_root: &Path, _objects: &Path) -> bool {
    false
}
