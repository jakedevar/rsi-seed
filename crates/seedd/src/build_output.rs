//! A boot-pinned directory. Only a session's UUID child is ever given to a worker.
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, mkdirat};
use nix::unistd::geteuid;
use rsi_common::worker_fs_isolation::{HostAnchors, never_grant, never_grant_conflict};
use rsi_common::{disk_filesystem, identity};
use rsid_core::build_volume;
use uuid::Uuid;

// The custody allocator takes function pointers and is installed once per process.
static DIRECTORY: OnceLock<Result<BuildDirectory, String>> = OnceLock::new();

pub(crate) struct BuildDirectory {
    path: PathBuf,
    pin: File,
    sandbox_base: PathBuf,
}

fn directory_flags() -> OFlag {
    OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

fn check_path(path: &Path) -> io::Result<()> {
    identity::check_not_old_harness(path).map_err(io::Error::other)?;
    if path.canonicalize()?.as_os_str() != path.as_os_str() {
        return Err(io::Error::other(
            "expected a canonical directory without symlinks",
        ));
    }
    Ok(())
}

impl BuildDirectory {
    pub(crate) fn check(value: &str, base: &Path) -> io::Result<Option<Self>> {
        if value.is_empty() {
            return Ok(None);
        }
        let path = PathBuf::from(value);
        check_path(&path)?;
        if path.starts_with(base) || base.starts_with(&path) || is_memory_filesystem(&path) {
            return Err(io::Error::other(
                "expected a disk directory separate from sandboxes",
            ));
        }
        let anchors = HostAnchors::for_this_host(base.to_owned())
            .ok_or_else(|| io::Error::other("missing host home"))?;
        if let Some(protected) =
            never_grant_conflict(&path.join(Uuid::nil().to_string()), &never_grant(&anchors))
        {
            return Err(io::Error::other(format!(
                "worker access would expose {protected}"
            )));
        }
        let pin = File::from(open(&path, directory_flags(), Mode::empty())?);
        let meta = pin.metadata()?;
        if meta.uid() != geteuid().as_raw() || meta.mode() & 0o722 != 0o700 {
            return Err(io::Error::other(
                "expected a writable directory owned by the daemon user without group or other write access",
            ));
        }
        Ok(Some(Self {
            path,
            pin,
            sandbox_base: base.to_owned(),
        }))
    }

    pub(crate) fn install(value: &str, base: &Path) -> io::Result<()> {
        let checked = match Self::check(value, base) {
            Ok(None) => return Ok(()),
            Ok(Some(dir)) => Ok(dir),
            Err(err) => {
                let message = format!(
                    "build_volume_dir {value}: {err}. Make the directory usable again or set \
                     build_volume_dir to another directory or to empty, then restart seedd."
                );
                tracing::warn!("{message}");
                Err(message)
            }
        };
        let ready = checked.is_ok();
        DIRECTORY
            .set(checked)
            .map_err(|_| io::Error::other("build directory already installed"))?;
        if ready {
            build_volume::install_worker(allocate, select);
            build_volume::install_root(value);
        }
        Ok(())
    }

    fn verify(&self) -> io::Result<()> {
        check_path(&self.path)?;
        let pinned = self.pin.metadata()?;
        let current = fs::metadata(&self.path)?;
        if (current.dev(), current.ino()) != (pinned.dev(), pinned.ino())
            || current.mode() & 0o022 != 0
        {
            return Err(io::Error::other("build directory changed since startup"));
        }
        Ok(())
    }

    fn session(&self, id: Uuid, create: bool) -> io::Result<PathBuf> {
        self.verify()?;
        let name = id.to_string();
        let path = self.path.join(&name);
        identity::check_not_old_harness(&path).map_err(io::Error::other)?;
        if create {
            match mkdirat(&self.pin, name.as_str(), Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(err) => return Err(err.into()),
            }
        }
        let fd = openat(&self.pin, name.as_str(), directory_flags(), Mode::empty())?;
        let dir = File::from(fd);
        let meta = dir.metadata()?;
        if meta.uid() != geteuid().as_raw() || meta.dev() != self.pin.metadata()?.dev() {
            return Err(io::Error::other(
                "expected a private session directory on the build disk",
            ));
        }
        if meta.mode() & 0o7777 != 0o700 {
            nix::sys::stat::fchmod(&dir, Mode::S_IRWXU)?;
            if dir.metadata()?.mode() & 0o7777 != 0o700 {
                return Err(io::Error::other(
                    "cannot secure the session build directory",
                ));
            }
        }
        check_path(&path)?;
        let current = fs::metadata(&path)?;
        if (meta.dev(), meta.ino()) != (current.dev(), current.ino()) {
            return Err(io::Error::other("session build directory changed"));
        }
        Ok(path)
    }
}

fn session_for(sandbox: &Path) -> Option<(&'static BuildDirectory, Uuid)> {
    let dir = DIRECTORY.get()?.as_ref().ok()?;
    let id = Uuid::parse_str(sandbox.file_name()?.to_str()?).ok()?;
    (sandbox == dir.sandbox_base.join(id.to_string())).then_some((dir, id))
}

fn select(sandbox: &Path) -> PathBuf {
    session_for(sandbox).map_or_else(
        || sandbox.join("target"),
        |(dir, id)| dir.path.join(id.to_string()),
    )
}

fn allocate(sandbox: &Path) -> io::Result<PathBuf> {
    let (dir, id) =
        session_for(sandbox).ok_or_else(|| io::Error::other("invalid session sandbox"))?;
    dir.session(id, true)
}

pub(crate) fn job_directory(source: Uuid, create: bool) -> io::Result<Option<PathBuf>> {
    match DIRECTORY.get() {
        Some(Ok(dir)) => dir.session(source, create).map(Some),
        Some(Err(message)) => Err(io::Error::other(message.as_str())),
        None => Ok(None),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn is_memory_filesystem(path: &Path) -> bool {
    nix::sys::statfs::statfs(path).is_ok_and(|filesystem| {
        filesystem.filesystem_type() == nix::sys::statfs::TMPFS_MAGIC
            || filesystem.filesystem_type() == nix::sys::statfs::FsType(0x8584_58f6)
    })
}

// #1612: macOS names the filesystem type instead of a magic number.
#[cfg(not(target_os = "linux"))]
pub(crate) fn is_memory_filesystem(path: &Path) -> bool {
    nix::sys::statfs::statfs(path)
        .is_ok_and(|filesystem| matches!(filesystem.filesystem_type_name(), "tmpfs" | "mfs"))
}

pub(crate) fn admit(
    local: &Path,
    runtime: &rsid_store::config::RuntimeConfig,
) -> rsid_core::error::Result<()> {
    use rsid_core::error::DaemonError;
    let floor = runtime
        .build_min_free_gib
        .load(std::sync::atomic::Ordering::Relaxed);
    let path = match DIRECTORY.get() {
        Some(Err(message)) => return Err(DaemonError::InvalidParam(message.clone())),
        Some(Ok(dir)) => {
            if runtime.worker_fs_isolation()
                != rsi_common::worker_fs_isolation::WorkerFsIsolationMode::Enforce
            {
                return Err(DaemonError::InvalidParam(
                    "build_volume_dir requires worker_fs_isolation=enforce".into(),
                ));
            }
            dir.verify()?;
            &dir.path
        }
        None => local,
    };
    if floor == 0 {
        return Ok(());
    }
    let disk = disk_filesystem::sample_existing_directory(path).map_err(|err| {
        DaemonError::Process(format!(
            "cannot check build_min_free_gib at {}: {err}",
            path.display()
        ))
    })?;
    if disk.free_bytes < floor << 30 {
        let detail = format!(
            "build disk {} at {} has {} bytes free, below build_min_free_gib={floor} GiB",
            disk.filesystem_id,
            path.display(),
            disk.free_bytes
        );
        return Err(DaemonError::StructuredRpc {
            rpc_code: rsi_common::rpc::INVALID_PARAMS,
            message: format!("build_capacity: {detail}"),
            data: serde_json::json!({"code":"build_capacity", "detail":detail}),
        });
    }
    Ok(())
}
