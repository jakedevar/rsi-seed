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
use rsi_common::types::Project;
use rsi_common::worker_fs_isolation::{
    HostAnchors, SYSTEM_RO, canonical_prefix, never_grant, never_grant_conflict,
};
use rsi_common::{disk_filesystem, identity};
use rsid_core::build_volume;
use rsid_store::config::RuntimeConfig;
use rsid_store::store::Store;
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

fn directory_error(path: &Path, reason: impl std::fmt::Display) -> String {
    format!(
        "build_volume_dir {}: {reason}. Make the directory usable again or set \
         build_volume_dir to another directory or to empty, then restart seedd.",
        path.display()
    )
}

pub(crate) fn check_location(
    path: &Path,
    anchors: &HostAnchors,
    xdg_config_home: Option<&Path>,
    projects: &[Project],
) -> io::Result<()> {
    if let Some(tree) = SYSTEM_RO
        .iter()
        .find(|tree| path.starts_with(tree) || path.starts_with(canonical_prefix(Path::new(tree))))
    {
        return Err(io::Error::other(format!(
            "inside the worker's system tree {tree}"
        )));
    }
    for protected in [
        anchors.data_dir.clone(),
        canonical_prefix(&anchors.home.join(".config")),
        canonical_prefix(&anchors.home.join(".local")),
    ]
    .into_iter()
    .chain(xdg_config_home.map(canonical_prefix))
    {
        if path.starts_with(&protected) || protected.starts_with(path) {
            return Err(io::Error::other(format!(
                "overlaps {}",
                protected.display()
            )));
        }
    }
    if let Some(project) = projects
        .iter()
        .filter_map(|project| project.path.as_deref())
        .find(|project| project.starts_with(path))
    {
        return Err(io::Error::other(format!(
            "contains registered project {}",
            project.display()
        )));
    }
    if crate::daemon_git::has_repository(path) {
        return Err(io::Error::other(
            "expected a directory outside Git repositories",
        ));
    }
    Ok(())
}

impl BuildDirectory {
    pub(crate) fn check(path: &Path, base: &Path, projects: &[Project]) -> io::Result<Self> {
        check_path(path)?;
        if path.starts_with(base) || base.starts_with(path) || is_memory_filesystem(path) {
            return Err(io::Error::other(
                "expected a disk directory separate from sandboxes",
            ));
        }
        let anchors = HostAnchors::for_this_host(base.to_owned())
            .ok_or_else(|| io::Error::other("missing host home"))?;
        let xdg_config_home = identity::env_var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        check_location(path, &anchors, xdg_config_home.as_deref(), projects)?;
        if let Some(protected) =
            never_grant_conflict(&path.join(Uuid::nil().to_string()), &never_grant(&anchors))
        {
            return Err(io::Error::other(format!(
                "worker access would expose {protected}"
            )));
        }
        let pin = File::from(open(path, directory_flags(), Mode::empty())?);
        let meta = pin.metadata()?;
        if meta.uid() != geteuid().as_raw() || meta.mode() & 0o722 != 0o700 {
            return Err(io::Error::other(
                "expected a writable directory owned by the daemon user without group or other write access",
            ));
        }
        Ok(Self {
            path: path.to_owned(),
            pin,
            sandbox_base: base.to_owned(),
        })
    }

    // The general settings loader skips invalid rows. A skipped build setting
    // must block launches just like a directory that failed its disk check.
    pub(crate) fn load(
        store: &Store,
        runtime: &RuntimeConfig,
        base: &Path,
    ) -> Result<Option<Self>, String> {
        let read = |field: &str| {
            store
                .get_daemon_setting(field)
                .map_err(|err| format!("{field}: {err}"))
        };
        if let Some(raw) = read("build_min_free_gib")? {
            let invalid = |why: String| {
                format!(
                    "build_min_free_gib '{raw}': {why}. Set build_min_free_gib to a whole number \
                     of GiB or zero, then restart seedd."
                )
            };
            let floor = serde_json::from_str(&raw)
                .map_err(|err| invalid(format!("invalid JSON: {err}")))?;
            runtime
                .stage_field("build_min_free_gib", &floor)
                .map_err(invalid)?;
        }
        let Some(value) = read("build_volume_dir")?.filter(|path| !path.is_empty()) else {
            return Ok(None);
        };
        let path = Path::new(&value);
        runtime
            .stage_field("build_volume_dir", &serde_json::json!(value))
            .map_err(|err| directory_error(path, err))?;
        let projects = store
            .load_projects()
            .map_err(|err| directory_error(path, err))?;
        Self::check(path, base, &projects)
            .map(Some)
            .map_err(|err| directory_error(path, err))
    }

    pub(crate) fn install(store: &Store, runtime: &RuntimeConfig, base: &Path) -> io::Result<()> {
        let Some(checked) = Self::load(store, runtime, base).transpose() else {
            return Ok(());
        };
        if let Err(message) = &checked {
            tracing::warn!("{message}");
        }
        let ready = checked.is_ok();
        DIRECTORY
            .set(checked)
            .map_err(|_| io::Error::other("build directory already installed"))?;
        if ready {
            build_volume::install_worker(allocate, select);
            build_volume::install_root(&runtime.build_volume_dir.read());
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

pub(crate) fn admit(local: &Path, runtime: &RuntimeConfig) -> rsid_core::error::Result<()> {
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
                return Err(DaemonError::InvalidParam(format!(
                    "build_volume_dir {} requires worker_fs_isolation=enforce. Enable it or clear build_volume_dir and restart seedd.",
                    dir.path.display()
                )));
            }
            dir.verify()
                .map_err(|err| DaemonError::InvalidParam(directory_error(&dir.path, err)))?;
            &dir.path
        }
        None => local,
    };
    check_space(path, floor)
}

pub(crate) fn check_space(path: &Path, floor: u64) -> rsid_core::error::Result<()> {
    use rsid_core::error::DaemonError;
    if floor == 0 {
        return Ok(());
    }
    let disk = disk_filesystem::sample_existing_directory(path).map_err(|err| {
        DaemonError::Process(format!(
            "cannot check build_min_free_gib={floor} GiB at {}: {err}. Check the build directory or set the floor to zero.",
            path.display()
        ))
    })?;
    if disk.free_bytes < floor << 30 {
        let detail = format!(
            "{} has {} GiB free, below build_min_free_gib={floor} GiB. Free up space or lower build_min_free_gib.",
            path.display(),
            disk.free_bytes >> 30
        );
        return Err(DaemonError::StructuredRpc {
            rpc_code: rsi_common::rpc::INVALID_PARAMS,
            message: format!("build_capacity: {detail}"),
            data: serde_json::json!({"code":"build_capacity", "detail":detail}),
        });
    }
    Ok(())
}
