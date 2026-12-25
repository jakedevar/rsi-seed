// #7744: a detached turn's launch-time confinement record sits beside its spool in the daemon-only turns dir, outside the worker grant.
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[must_use]
pub fn launch_confinement_path(spool_dir: &Path, invocation_id: Uuid) -> Option<PathBuf> {
    Some(
        spool_dir
            .parent()?
            .join(format!("{invocation_id}.launch.json")),
    )
}

/// # Errors
/// The record exists but cannot be removed.
pub fn remove_launch_confinement(spool_dir: &Path, invocation_id: Uuid) -> std::io::Result<()> {
    let Some(path) = launch_confinement_path(spool_dir, invocation_id) else {
        return Ok(());
    };
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_sits_beside_the_spool_and_removal_tolerates_its_absence() {
        let dir = tempfile::tempdir().unwrap();
        let invocation = Uuid::new_v4();
        let spool = dir.path().join("turns").join(invocation.to_string());
        std::fs::create_dir_all(&spool).unwrap();
        let record = launch_confinement_path(&spool, invocation).unwrap();
        assert_eq!(
            record,
            dir.path()
                .join("turns")
                .join(format!("{invocation}.launch.json"))
        );
        std::fs::write(&record, b"{}").unwrap();
        remove_launch_confinement(&spool, invocation).unwrap();
        assert!(std::fs::symlink_metadata(&record).is_err());
        remove_launch_confinement(&spool, invocation).unwrap();
        assert_eq!(launch_confinement_path(Path::new("/"), invocation), None);
    }
}
