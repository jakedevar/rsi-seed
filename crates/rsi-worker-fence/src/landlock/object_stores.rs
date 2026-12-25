use super::{FenceError, SessionFsPolicy};
#[cfg(target_os = "linux")]
use super::{add_path_rule, bound_to_policy_path, linux};
use rsi_common::worker_fs_isolation::FsAccess;
#[cfg(target_os = "linux")]
use rsi_common::worker_fs_isolation::FsGrant;
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

struct Stores {
    base: PathBuf,
    sessions: Mutex<HashMap<PathBuf, PathBuf>>,
}

static STORES: OnceLock<Stores> = OnceLock::new();

/// Installed once by the daemon, before providers or the canary run.
pub fn reserve_object_stores(base: &Path) -> bool {
    STORES
        .set(Stores {
            base: base.to_owned(),
            sessions: Mutex::default(),
        })
        .is_ok()
}

/// Bind only after custody has authenticated the root. A session cannot
/// change repositories, even on a later provider start.
pub fn bind_object_store(root: &Path, objects: &Path) -> bool {
    STORES
        .get()
        .is_some_and(|stores| stores.bind(root, objects))
}

impl Stores {
    fn bind(&self, root: &Path, objects: &Path) -> bool {
        let Some(key) = objects
            .strip_prefix(&self.base)
            .ok()
            .and_then(|rest| rest.components().next())
            .and_then(|part| part.as_os_str().to_str())
        else {
            return false;
        };
        if key.len() != 64
            || !key.bytes().all(|c| c.is_ascii_hexdigit())
            || objects != self.base.join(key).join("repo/objects")
            || !objects.is_dir()
            || std::fs::canonicalize(objects).as_deref().ok() != Some(objects)
            || !root.is_dir()
            || std::fs::canonicalize(root).as_deref().ok() != Some(root)
        {
            return false;
        }
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions
            .entry(root.to_owned())
            .or_insert_with(|| objects.to_owned())
            .as_path()
            == objects
    }

    #[cfg(target_os = "linux")]
    fn check(&self, path: &Path) -> Result<(), FenceError> {
        if path.starts_with(&self.base) || self.base.starts_with(path) {
            return Err(FenceError::Construction(format!(
                "ordinary grant {} overlaps the reserved repository stores",
                path.display()
            )));
        }
        Ok(())
    }

    // #1613: the one store bound to the policy's sandbox, shared by the Landlock rule and the Seatbelt profile.
    fn bound_for(&self, policy: &SessionFsPolicy) -> Result<Option<PathBuf>, FenceError> {
        let mut roots = policy
            .grants
            .iter()
            .filter(|g| g.source == "sandbox" && g.access == FsAccess::Rw);
        let Some(root) = roots.next() else {
            return Ok(None);
        };
        if roots.next().is_some() {
            return Err(FenceError::Construction("ambiguous worker sandbox".into()));
        }
        Ok(self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&root.path)
            .cloned())
    }

    #[cfg(target_os = "linux")]
    fn grant(&self, ruleset: &OwnedFd, policy: &SessionFsPolicy) -> Result<(), FenceError> {
        let Some(path) = self.bound_for(policy)? else {
            return Ok(());
        };
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_PATH | nix::libc::O_CLOEXEC | nix::libc::O_DIRECTORY)
            .open(&path)
            .map_err(|e| {
                FenceError::Construction(format!("object store {}: {e}", path.display()))
            })?;
        let grant = FsGrant {
            path,
            source: "seed_object_store".into(),
            access: FsAccess::Ro,
        };
        bound_to_policy_path(&handle, &grant)?;
        // FsAccess::Ro normally carries EXECUTE. An object store never does.
        add_path_rule(
            ruleset,
            &handle,
            linux::READ_FILE | linux::READ_DIR,
            &grant.path,
        )
    }
}

#[cfg(target_os = "linux")]
pub(super) fn grant(ruleset: &OwnedFd, policy: &SessionFsPolicy) -> Result<(), FenceError> {
    STORES
        .get()
        .map_or(Ok(()), |stores| stores.grant(ruleset, policy))
}

// Landlock unions rules. Even an extra path, an old pinned alternate or a
// system-directory alias must not cover any part of the reserved namespace.
#[cfg(target_os = "linux")]
pub(super) fn check_ordinary_grant(
    handle: &std::fs::File,
    grant: &FsGrant,
) -> Result<(), FenceError> {
    let Some(stores) = STORES.get() else {
        return Ok(());
    };
    if grant.source == super::SYSTEM_SOURCE {
        let path = std::fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd()))
            .map_err(|e| FenceError::Construction(format!("cannot resolve system grant: {e}")))?;
        stores.check(&path)
    } else {
        stores.check(&grant.path)
    }
}

// #1613: the registry the Seatbelt profile reads: the reserved base and the store bound to a policy.
#[cfg(target_os = "macos")]
pub(crate) fn reserved_object_stores() -> Option<&'static Path> {
    STORES.get().map(|stores| stores.base.as_path())
}

#[cfg(target_os = "macos")]
pub(crate) fn bound_object_store(policy: &SessionFsPolicy) -> Result<Option<PathBuf>, FenceError> {
    STORES
        .get()
        .map_or(Ok(None), |stores| stores.bound_for(policy))
}
