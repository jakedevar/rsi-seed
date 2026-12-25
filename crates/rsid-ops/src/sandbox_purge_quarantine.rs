use crate::error::{DaemonError, Result};
use crate::sandbox::git_worktree::{self, pinned_sandbox};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const PURGE_QUARANTINE_DIR: &str = ".purge-quarantine";

pub struct QuarantinedRoot {
    origin: PathBuf,
    original_root: PathBuf,
    quarantine_root: PathBuf,
    session_id: Uuid,
    is_private: bool,
    active: bool,
}

impl QuarantinedRoot {
    pub fn move_into(
        sandbox_base: &Path,
        allocation_id: Uuid,
        origin: &Path,
        original_root: &Path,
        session_id: Uuid,
        is_private: bool,
    ) -> Result<Self> {
        let quarantine_root =
            ensure_purge_quarantine_dir(sandbox_base)?.join(allocation_id.to_string());
        move_sandbox_root(
            origin,
            session_id,
            is_private,
            original_root,
            &quarantine_root,
        )?;
        Ok(Self {
            origin: origin.to_path_buf(),
            original_root: original_root.to_path_buf(),
            quarantine_root,
            session_id,
            is_private,
            active: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.quarantine_root
    }

    pub fn restore_now(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Err(error) = move_sandbox_root(
            &self.origin,
            self.session_id,
            self.is_private,
            &self.quarantine_root,
            &self.original_root,
        ) {
            tracing::warn!(
                session_id = %self.session_id,
                quarantine = %self.quarantine_root.display(),
                original = %self.original_root.display(),
                error = %error,
                "Archived sandbox purge could not restore a retained quarantined root"
            );
        }
    }

    pub const fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for QuarantinedRoot {
    fn drop(&mut self) {
        self.restore_now();
    }
}

fn move_sandbox_root(
    origin: &Path,
    session_id: Uuid,
    is_private: bool,
    from: &Path,
    to: &Path,
) -> Result<()> {
    if is_private {
        return rename_directory_noreplace(from, to);
    }
    let holder = git_worktree::RepositoryHolder::Operation("sandbox_purge");
    let owner = git_worktree::RepositoryHolderOwner::Session(session_id);
    git_worktree::with_repository_mutation_for(origin, holder, owner, || {
        git_worktree::move_linked_worktree_non_force_locked(origin, from, to)
    })
}

pub fn purge_quarantine_root(sandbox_base: &Path, allocation_id: Uuid) -> Result<PathBuf> {
    let canonical_base = std::fs::canonicalize(sandbox_base)
        .map_err(|_| DaemonError::Process("sandbox base is unavailable".into()))?;
    Ok(canonical_base
        .join(PURGE_QUARANTINE_DIR)
        .join(allocation_id.to_string()))
}

fn ensure_purge_quarantine_dir(sandbox_base: &Path) -> Result<PathBuf> {
    let canonical_base = std::fs::canonicalize(sandbox_base)
        .map_err(|_| DaemonError::Process("sandbox base is unavailable".into()))?;
    let quarantine_parent = canonical_base.join(PURGE_QUARANTINE_DIR);
    match std::fs::symlink_metadata(&quarantine_parent) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(DaemonError::Process(
                "purge quarantine parent is not a directory".into(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&quarantine_parent) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(DaemonError::Process(format!(
                        "purge quarantine directory creation failed: {e}"
                    )));
                }
            }
        }
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "purge quarantine parent probe failed: {error}"
            )));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let base_meta = std::fs::symlink_metadata(&canonical_base)
            .map_err(|e| DaemonError::Process(format!("sandbox base probe failed: {e}")))?;
        let dir_meta = std::fs::symlink_metadata(&quarantine_parent).map_err(|e| {
            DaemonError::Process(format!("purge quarantine parent probe failed: {e}"))
        })?;
        if dir_meta.file_type().is_symlink()
            || !dir_meta.is_dir()
            || dir_meta.dev() != base_meta.dev()
            || dir_meta.mode() & 0o077 != 0
        {
            return Err(DaemonError::Process(
                "purge quarantine parent is not private and same-device".into(),
            ));
        }
    }
    Ok(quarantine_parent)
}

fn rename_directory_noreplace(from: &Path, to: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            from,
            rustix::fs::CWD,
            to,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(|e| DaemonError::Process(format!("atomic quarantine rename failed: {e}")))?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        match std::fs::symlink_metadata(to) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(DaemonError::Process(
                    "quarantine rename destination already exists".into(),
                ));
            }
            Err(e) => {
                return Err(DaemonError::Process(format!(
                    "quarantine rename destination probe failed: {e}"
                )));
            }
        }
        std::fs::rename(from, to)
            .map_err(|e| DaemonError::Process(format!("quarantine rename failed: {e}")))
    }
}

pub fn recover_orphaned_purge_quarantine(
    sandbox_base: &Path,
    origin: &Path,
    root: &Path,
    allocation_id: Uuid,
    session_id: Uuid,
) -> Result<bool> {
    let quarantine_root = purge_quarantine_root(sandbox_base, allocation_id)?;
    match std::fs::symlink_metadata(&quarantine_root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            let sandbox = pinned_sandbox::PinnedSandbox::prove(origin, &quarantine_root)?;
            move_sandbox_root(
                origin,
                session_id,
                sandbox.layout() == git_worktree::private_layout::SandboxLayout::Private,
                &quarantine_root,
                root,
            )?;
            Ok(true)
        }
        Ok(_) => Err(DaemonError::Process(
            "orphaned purge quarantine entry is not a directory".into(),
        )),
        Err(e) => Err(DaemonError::Process(format!(
            "orphaned purge quarantine probe failed: {e}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_quarantine_guard_restores_private_root() {
        let base = tempfile::tempdir().expect("sandbox base");
        let id = Uuid::new_v4();
        let root = base.path().join(id.to_string());
        std::fs::create_dir(&root).expect("sandbox root");
        std::fs::write(root.join("work"), "saved work").expect("sandbox file");

        let guard = QuarantinedRoot::move_into(base.path(), id, base.path(), &root, id, true)
            .expect("quarantine sandbox");
        assert_eq!(
            std::fs::read_to_string(guard.path().join("work")).expect("quarantined work"),
            "saved work"
        );

        drop(guard);
        assert_eq!(
            std::fs::read_to_string(root.join("work")).expect("restored work"),
            "saved work"
        );
    }

    #[test]
    fn quarantine_move_preserves_an_existing_destination() {
        let base = tempfile::tempdir().expect("sandbox base");
        let id = Uuid::new_v4();
        let root = base.path().join(id.to_string());
        std::fs::create_dir(&root).expect("sandbox root");
        std::fs::write(root.join("work"), "saved work").expect("sandbox file");
        let destination = ensure_purge_quarantine_dir(base.path())
            .expect("quarantine directory")
            .join(id.to_string());
        std::fs::create_dir(&destination).expect("existing quarantine entry");

        assert!(QuarantinedRoot::move_into(base.path(), id, base.path(), &root, id, true).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("work")).expect("retained work"),
            "saved work"
        );
        assert_eq!(
            std::fs::read_dir(destination)
                .expect("retained entry")
                .count(),
            0
        );
    }
}
