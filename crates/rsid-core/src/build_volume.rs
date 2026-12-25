//! Install-local placement policy. Existing output is never moved by a setting.
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ROOT: OnceLock<Option<BuildVolume>> = OnceLock::new();
pub const WORKER_CACHE_DIR: &str = "agent-sccache";
const WORKER_CACHE_SOCKET: &str = "server.sock";
const RELEASE_TARGET_DIR: &str = "release-target";
type Allocate = fn(&Path) -> std::io::Result<PathBuf>;
type Select = fn(&Path) -> PathBuf;
static WORKER: OnceLock<(Allocate, Select)> = OnceLock::new();

/// Placement is pinned once at boot; staging settings cannot redirect live jobs.
pub fn install_root(path: &str) {
    install_root_excluding_release_roots(path, &[]);
}

pub fn install_root_excluding_release_roots(path: &str, protected: &[PathBuf]) {
    ROOT.get_or_init(|| {
        (!path.is_empty()).then(|| {
            let root = PathBuf::from(path);
            let dedicated =
                DedicatedVolume::select(&root, &rsi_common::identity::data_dir(), protected);
            BuildVolume { root, dedicated }
        })
    });
}

pub fn root() -> Option<PathBuf> {
    ROOT.get()?.as_ref().map(|volume| volume.root.clone())
}

struct BuildVolume {
    root: PathBuf,
    dedicated: Option<DedicatedVolume>,
}

pub struct WorkerCachePaths {
    pub dir: PathBuf,
    pub socket: PathBuf,
}

struct DedicatedVolume {
    volume: PathBuf,
    filesystem_id: u64,
    #[cfg(target_os = "linux")]
    release: Option<ReleasePin>,
}

#[cfg(target_os = "linux")]
#[derive(PartialEq, Eq)]
struct DirectoryIdentity(u64, u64);

#[cfg(target_os = "linux")]
impl DirectoryIdentity {
    fn read(path: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() || path.canonicalize()? != path {
            return Err(std::io::Error::other(
                "release path is not a canonical directory",
            ));
        }
        Ok(Self(metadata.dev(), metadata.ino()))
    }
}

#[cfg(target_os = "linux")]
struct ReleasePin {
    volume: DirectoryIdentity,
    target: OnceLock<DirectoryIdentity>,
}

impl DedicatedVolume {
    fn select(volume: &Path, data: &Path, protected: &[PathBuf]) -> Option<Self> {
        use rsi_common::disk_filesystem::{sample, sample_existing_directory};
        Self::select_on(
            volume,
            sample(data).ok()?.filesystem_id,
            sample(Path::new("/")).ok()?.filesystem_id,
            protected,
            |path| {
                sample_existing_directory(path)
                    .ok()
                    .map(|sample| sample.filesystem_id)
            },
        )
    }

    fn select_on(
        volume: &Path,
        data_filesystem: u64,
        root_filesystem: u64,
        protected: &[PathBuf],
        filesystem: impl FnOnce(&Path) -> Option<u64>,
    ) -> Option<Self> {
        let volume = volume.canonicalize().ok()?;
        let filesystem_id = filesystem(&volume)?;
        // #8056: an unmounted placeholder on / is not a dedicated volume, even when home has its own mount.
        if filesystem_id == data_filesystem || filesystem_id == root_filesystem {
            return None;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = protected;
        Some(Self {
            #[cfg(target_os = "linux")]
            release: ReleasePin::new(&volume, protected),
            volume,
            filesystem_id,
        })
    }

    fn directory(&self, name: &str) -> std::io::Result<PathBuf> {
        self.check_filesystem(&self.volume)?;
        let dir = self.volume.join(name);
        match std::fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => self.check_filesystem(&dir)?,
            Ok(_) => {
                return Err(std::io::Error::other(format!(
                    "{name} is not a real directory"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(dir)
    }

    fn check_filesystem(&self, path: &Path) -> std::io::Result<()> {
        let sample = rsi_common::disk_filesystem::sample_existing_directory(path)?;
        if sample.filesystem_id != self.filesystem_id {
            return Err(std::io::Error::other("dedicated build filesystem changed"));
        }
        Ok(())
    }

    fn worker_cache_paths(&self) -> std::io::Result<WorkerCachePaths> {
        let dir = self.volume.join(WORKER_CACHE_DIR);
        let socket = dir.join(WORKER_CACHE_SOCKET);
        if !socket
            .to_str()
            .is_some_and(|path| path.len() < 104 && !path.contains(['\n', '\0']))
        {
            return Err(std::io::Error::other(
                "worker cache socket path is too long or invalid",
            ));
        }
        Ok(WorkerCachePaths { dir, socket })
    }

    fn prepare(&self) -> std::io::Result<WorkerCachePaths> {
        let paths = self.worker_cache_paths()?;
        self.directory(WORKER_CACHE_DIR)?;
        self.create_child(WORKER_CACHE_DIR, None)?;
        self.directory(WORKER_CACHE_DIR)?;
        self.check_filesystem(&paths.dir)?;
        Ok(paths)
    }

    fn create_child(&self, name: &str, expected: Option<(u64, u64)>) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, fstat, mkdirat, open, stat};
            let volume = open(
                &self.volume,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            let pinned = fstat(&volume)?;
            self.check_filesystem(&self.volume)?;
            let current = stat(&self.volume)?;
            let identity = (pinned.st_dev as u64, pinned.st_ino as u64);
            if identity != (current.st_dev as u64, current.st_ino as u64)
                || expected.is_some_and(|expected| expected != identity)
            {
                return Err(std::io::Error::other("dedicated build volume changed"));
            }
            match mkdirat(&volume, name, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(not(unix))]
        let _ = (name, expected);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn release_target(&self, pin: &ReleasePin, create: bool) -> std::io::Result<PathBuf> {
        if DirectoryIdentity::read(&self.volume)? != pin.volume {
            return Err(std::io::Error::other("release build volume changed"));
        }
        let path = self.directory(RELEASE_TARGET_DIR)?;
        if create && pin.target.get().is_none() {
            self.create_child(RELEASE_TARGET_DIR, Some((pin.volume.0, pin.volume.1)))?;
        }
        let identity = DirectoryIdentity::read(&path)?;
        self.check_filesystem(&path)?;
        if DirectoryIdentity::read(&self.volume)? != pin.volume
            || *pin.target.get_or_init(|| identity) != DirectoryIdentity::read(&path)?
        {
            return Err(std::io::Error::other("release target directory changed"));
        }
        Ok(path)
    }
}

#[cfg(target_os = "linux")]
impl ReleasePin {
    fn new(volume: &Path, protected: &[PathBuf]) -> Option<Self> {
        let target = volume.join(RELEASE_TARGET_DIR);
        if protected.iter().any(|root| {
            let root = root.canonicalize().unwrap_or_else(|_| root.clone());
            target.starts_with(&root) || root.starts_with(&target)
        }) {
            return None;
        }
        Some(Self {
            volume: DirectoryIdentity::read(volume).ok()?,
            target: DirectoryIdentity::read(&target)
                .ok()
                .map_or_else(OnceLock::new, OnceLock::from),
        })
    }
}

fn dedicated_volume() -> Option<&'static DedicatedVolume> {
    ROOT.get()?.as_ref()?.dedicated.as_ref()
}

#[cfg(target_os = "linux")]
fn release_volume() -> Option<(&'static DedicatedVolume, &'static ReleasePin)> {
    let volume = dedicated_volume()?;
    Some((volume, volume.release.as_ref()?))
}

#[must_use]
pub fn release_target_dir_in(data: &Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    if let Some((volume, _)) = release_volume() {
        return volume.volume.join(RELEASE_TARGET_DIR);
    }
    data.join("staging").join(RELEASE_TARGET_DIR)
}

pub fn prepare_release_target(data: &Path) -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some((volume, pin)) = release_volume() {
        return volume.release_target(pin, true);
    }
    let path = release_target_dir_in(data);
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

pub fn dedicated_release_target() -> Option<std::io::Result<(PathBuf, u64)>> {
    #[cfg(target_os = "linux")]
    if let Some((volume, pin)) = release_volume() {
        return Some(
            volume
                .release_target(pin, false)
                .map(|path| (path, volume.filesystem_id)),
        );
    }
    None
}

pub fn check_release_target(data: &Path, target: &Path) -> std::io::Result<()> {
    if target != release_target_dir_in(data) {
        return Err(std::io::Error::other("release target placement changed"));
    }
    #[cfg(target_os = "linux")]
    if let Some((volume, pin)) = release_volume() {
        volume.release_target(pin, false)?;
    }
    Ok(())
}

pub fn worker_cache_directories(data: &Path) -> Vec<PathBuf> {
    worker_cache_directories_on(data, dedicated_volume())
}

fn worker_cache_directories_on(data: &Path, dedicated: Option<&DedicatedVolume>) -> Vec<PathBuf> {
    let legacy = data.join(WORKER_CACHE_DIR);
    let mut dirs = Vec::new();
    if dedicated.is_none()
        || !std::fs::symlink_metadata(&legacy)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        dirs.push(legacy);
    }
    dirs.extend(dedicated.and_then(|volume| volume.directory(WORKER_CACHE_DIR).ok()));
    dirs
}

#[cfg(target_os = "linux")]
pub fn dedicated_worker_cache() -> std::io::Result<Option<(PathBuf, u64)>> {
    dedicated_volume()
        .map(|volume| Ok((volume.worker_cache_paths()?.dir, volume.filesystem_id)))
        .transpose()
}

pub fn prepare_worker_cache(data: &Path) -> std::io::Result<WorkerCachePaths> {
    if let Some(cache) = dedicated_volume() {
        return cache.prepare();
    }
    let dir = data.join(WORKER_CACHE_DIR);
    let socket = dir.join(WORKER_CACHE_SOCKET);
    Ok(WorkerCachePaths { dir, socket })
}

pub fn build_targets(data: &Path) -> PathBuf {
    root()
        .unwrap_or_else(|| data.to_path_buf())
        .join("build-targets")
}

pub fn pool(data: &Path) -> PathBuf {
    root()
        .unwrap_or_else(|| data.to_path_buf())
        .join("target-pool")
}

/// The merge queue's lander Cargo target (#5636): on the build volume when one
/// is configured, else `<data>/queue/target`.
pub fn queue_target(data: &Path) -> PathBuf {
    queue_target_on(root().as_deref(), &data.join("queue"))
}

/// [`queue_target`] for an explicit volume and queue workspace.
pub fn queue_target_on(volume: Option<&Path>, queue: &Path) -> PathBuf {
    volume.map_or_else(
        || queue.join("target"),
        |volume| volume.join("queue-target"),
    )
}

pub const SHADOW_LANE_DIR: &str = "shadow-lane";
pub const SHADOW_VOLUME_DIR: &str = "queue-shadow-lane";

/// Format: `<build volume>/queue-shadow-lane/queue-target`, else `<data>/queue/shadow-lane/target`
pub fn shadow_queue_target(data: &Path) -> PathBuf {
    shadow_queue_target_on(root().as_deref(), &data.join("queue"))
}

pub fn shadow_queue_target_on(volume: Option<&Path>, queue: &Path) -> PathBuf {
    queue_target_on(
        volume
            .map(|volume| volume.join(SHADOW_VOLUME_DIR))
            .as_deref(),
        &queue.join(SHADOW_LANE_DIR),
    )
}

/// The merge queue's compile-probe directory (its clones and Cargo target,
/// #5636): on the build volume when one is configured, else
/// `<data>/queue/compile-probe`.
pub fn compile_probe(data: &Path) -> PathBuf {
    compile_probe_on(root().as_deref(), &data.join("queue"))
}

/// [`compile_probe`] for an explicit volume and queue workspace.
pub fn compile_probe_on(volume: Option<&Path>, queue: &Path) -> PathBuf {
    volume.map_or_else(
        || queue.join("compile-probe"),
        |volume| volume.join("queue-compile-probe"),
    )
}

/// The pre-volume queue directories `(target, compile probe)` left on the data
/// filesystem once a build volume is configured; `None` without a volume. Only
/// boundary reclaim reads them: no new build writes there.
pub fn legacy_queue_dirs(data: &Path) -> Option<(PathBuf, PathBuf)> {
    root()?;
    let queue = data.join("queue");
    Some((
        queue_target_on(None, &queue),
        compile_probe_on(None, &queue),
    ))
}

pub fn install_worker(allocate: Allocate, select: Select) {
    let _ = WORKER.set((allocate, select));
}

pub fn worker_target(sandbox: &Path) -> PathBuf {
    if root().is_none() {
        return sandbox.join("target");
    }
    WORKER
        .get()
        .map_or_else(|| sandbox.join("target"), |(_, select)| select(sandbox))
}

pub const WORKER_TARGET_SHELL_FILES: [&str; 4] = [
    ".rsi-scratch-record",
    "CACHEDIR.TAG",
    ".rsi-build-env.json",
    ".rsi-scoped-compiled",
];

// #7868: a reclaimed worker target is restored as a recorded shell; only output beyond it counts.
pub fn worker_target_has_output(sandbox: &Path) -> bool {
    let target = worker_target(sandbox);
    target != sandbox.join("target") && holds_output_beyond_shell(&target)
}

pub fn holds_output_beyond_shell(target: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(target) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let shell = entry
            .file_name()
            .to_str()
            .is_some_and(|name| WORKER_TARGET_SHELL_FILES.contains(&name));
        !shell || !entry.file_type().is_ok_and(|kind| kind.is_file())
    })
}

pub fn allocate_worker(sandbox: &Path) -> std::io::Result<PathBuf> {
    if root().is_none() {
        return Ok(sandbox.join("target"));
    }
    let (allocate, _) = WORKER
        .get()
        .ok_or_else(|| std::io::Error::other("build volume allocator is not installed"))?;
    allocate(sandbox)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_cache_requires_an_existing_distinct_capacity_pool_8056() {
        let dir = tempfile::tempdir().unwrap();
        let volume = dir.path().canonicalize().unwrap();
        assert!(
            DedicatedVolume::select_on(&volume.join("missing"), 1, 2, &[], |_| Some(3)).is_none()
        );
        assert!(DedicatedVolume::select_on(&volume, 1, 2, &[], |_| Some(1)).is_none());
        assert!(DedicatedVolume::select_on(&volume, 1, 2, &[], |_| Some(2)).is_none());
        assert!(DedicatedVolume::select_on(&volume, 1, 2, &[], |_| None).is_none());
        let cache = DedicatedVolume::select_on(&volume, 1, 2, &[], |probed| {
            assert_eq!(probed, volume);
            Some(3)
        })
        .unwrap();
        assert_eq!(cache.filesystem_id, 3);
        assert_eq!(cache.volume, volume);
    }

    #[cfg(unix)]
    #[test]
    fn worker_cache_prepares_a_real_directory_on_its_pinned_filesystem_8056() {
        use rsi_common::disk_filesystem::sample_existing_directory;
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let volume = temp.path().canonicalize().unwrap();
        let filesystem_id = sample_existing_directory(&volume).unwrap().filesystem_id;
        let fixture =
            |id| DedicatedVolume::select_on(&volume, id ^ 2, id ^ 4, &[], |_| Some(id)).unwrap();
        let unavailable = fixture(filesystem_id ^ 1);
        assert_eq!(
            unavailable.prepare().err().unwrap().to_string(),
            "dedicated build filesystem changed"
        );
        let cache = fixture(filesystem_id);
        let paths = cache.prepare().unwrap();
        assert_eq!(paths.dir, volume.join("agent-sccache"));
        assert_eq!(paths.socket, paths.dir.join("server.sock"));
        assert_eq!(
            sample_existing_directory(&paths.dir).unwrap().filesystem_id,
            filesystem_id
        );
        std::fs::remove_dir(&paths.dir).unwrap();
        std::os::unix::fs::symlink(&volume, &paths.dir).unwrap();
        assert_eq!(
            cache.prepare().err().unwrap().to_string(),
            "agent-sccache is not a real directory"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn release_target_rejects_invalid_children_and_lost_or_replaced_pins_8069() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let volume = root.join("volume");
        std::fs::create_dir(&volume).unwrap();
        let id = rsi_common::disk_filesystem::sample_existing_directory(&volume)
            .unwrap()
            .filesystem_id;
        let pinned =
            DedicatedVolume::select_on(&volume, id ^ 1, id ^ 2, &[], |_| Some(id)).unwrap();
        let pin = pinned.release.as_ref().unwrap();
        let protected =
            DedicatedVolume::select_on(&volume, id ^ 1, id ^ 2, &[root.clone()], |_| Some(id))
                .unwrap();
        assert!(protected.release.is_none());
        assert_eq!(protected.volume, volume);
        let target = volume.join(RELEASE_TARGET_DIR);
        std::os::unix::fs::symlink(&root, &target).unwrap();
        assert!(pinned.release_target(pin, true).is_err());
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&target, "not a directory").unwrap();
        assert!(pinned.release_target(pin, true).is_err());
        std::fs::remove_file(&target).unwrap();
        assert_eq!(pinned.release_target(pin, true).unwrap(), target);
        assert_eq!(pinned.release_target(pin, false).unwrap(), target);

        let original = volume.join("original");
        std::fs::rename(&target, &original).unwrap();
        assert!(pinned.release_target(pin, true).is_err());
        std::fs::create_dir(&target).unwrap();
        assert!(pinned.release_target(pin, false).is_err());
        std::fs::remove_dir(&target).unwrap();
        std::fs::rename(&original, &target).unwrap();

        let moved = root.join("moved-volume");
        std::fs::rename(&volume, &moved).unwrap();
        assert!(pinned.release_target(pin, true).is_err());
        std::fs::create_dir(&volume).unwrap();
        assert!(pinned.release_target(pin, true).is_err());
        assert_eq!(std::fs::read_dir(&volume).unwrap().count(), 0);
        std::fs::remove_dir(&volume).unwrap();
        std::fs::rename(&moved, &volume).unwrap();
        assert_eq!(pinned.release_target(pin, false).unwrap(), target);
    }

    #[test]
    fn a_recorded_shell_holds_no_output_and_anything_else_does_7868() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("rsi-build-0123456789abcdef");
        assert!(!holds_output_beyond_shell(&target), "absent");
        std::fs::create_dir(&target).unwrap();
        for name in WORKER_TARGET_SHELL_FILES {
            std::fs::write(target.join(name), b"shell").unwrap();
        }
        assert!(!holds_output_beyond_shell(&target), "the restored shell");
        std::fs::create_dir(target.join("debug")).unwrap();
        assert!(holds_output_beyond_shell(&target), "a profile directory");
        std::fs::remove_dir(target.join("debug")).unwrap();
        std::fs::remove_file(target.join("CACHEDIR.TAG")).unwrap();
        std::fs::create_dir(target.join("CACHEDIR.TAG")).unwrap();
        assert!(
            holds_output_beyond_shell(&target),
            "a shell name that is a directory"
        );
        let sandbox = dir.path().join("sandbox");
        assert!(
            !worker_target_has_output(&sandbox),
            "without a build volume the in-root target is the lane's own"
        );
    }

    #[test]
    #[cfg(unix)]
    fn dedicated_cache_inventory_drops_the_missing_legacy_directory() {
        let temp = tempfile::tempdir().unwrap();
        let volume = temp.path().canonicalize().unwrap();
        let data = volume.join("daemon-data");
        let legacy = data.join(WORKER_CACHE_DIR);
        let live = volume.join(WORKER_CACHE_DIR);
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir(&live).unwrap();
        let dedicated = DedicatedVolume {
            filesystem_id: rsi_common::disk_filesystem::sample_existing_directory(&volume)
                .unwrap()
                .filesystem_id,
            volume,
            #[cfg(target_os = "linux")]
            release: None,
        };
        assert_eq!(
            worker_cache_directories_on(&data, Some(&dedicated)),
            vec![legacy.clone(), live.clone()]
        );
        std::fs::remove_dir(&legacy).unwrap();
        assert_eq!(
            worker_cache_directories_on(&data, Some(&dedicated)),
            vec![live]
        );
        assert_eq!(worker_cache_directories_on(&data, None), vec![legacy]);
    }

    #[test]
    fn boot_placement_is_frozen_and_allocator_failure_is_preserved() {
        const CHILD: &str = "SEED_BUILD_VOLUME_POLICY_TEST";
        if rsi_common::identity::env_var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "build_volume::tests::boot_placement_is_frozen_and_allocator_failure_is_preserved",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("SEED_SESSION_TOKEN")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let sandbox = Path::new("source");
        let data = Path::new("daemon-data");
        let default_cache = data.join("agent-sccache");
        let legacy_release = data.join("staging/release-target");
        assert_eq!(release_target_dir_in(data), legacy_release);
        let paths = prepare_worker_cache(data).unwrap();
        assert_eq!(paths.dir, default_cache);
        assert_eq!(paths.socket, default_cache.join("server.sock"));
        assert_eq!(worker_cache_directories(data), vec![default_cache]);
        assert_eq!(worker_target(sandbox), sandbox.join("target"));
        assert_eq!(allocate_worker(sandbox).unwrap(), sandbox.join("target"));
        assert_eq!(pool(data), data.join("target-pool"));
        assert_eq!(build_targets(data), data.join("build-targets"));
        assert_eq!(queue_target(data), data.join("queue/target"));
        assert_eq!(compile_probe(data), data.join("queue/compile-probe"));
        assert_eq!(legacy_queue_dirs(data), None);
        install_root("build-volume");
        install_root("ignored-setting-update");
        assert_eq!(root(), Some(PathBuf::from("build-volume")));
        assert_eq!(release_target_dir_in(data), legacy_release);
        assert!(dedicated_release_target().is_none());
        assert_eq!(
            worker_cache_directories(data),
            vec![data.join("agent-sccache")]
        );
        assert_eq!(
            prepare_worker_cache(data).unwrap().dir,
            data.join("agent-sccache")
        );
        assert_eq!(pool(data), Path::new("build-volume").join("target-pool"));
        // #5636: the queue's targets follow the volume; the old ones are legacy.
        assert_eq!(
            queue_target(data),
            Path::new("build-volume").join("queue-target")
        );
        assert_eq!(
            compile_probe(data),
            Path::new("build-volume").join("queue-compile-probe")
        );
        assert_eq!(
            legacy_queue_dirs(data),
            Some((data.join("queue/target"), data.join("queue/compile-probe")))
        );
        assert!(allocate_worker(sandbox).is_err());
        install_worker(
            |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            |source| build_targets(Path::new("unused")).join(source),
        );
        assert_eq!(
            worker_target(sandbox),
            Path::new("build-volume").join("build-targets/source")
        );
        assert_eq!(
            allocate_worker(sandbox).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}
