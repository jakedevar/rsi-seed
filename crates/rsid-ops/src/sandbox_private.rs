//! Ingest, reads and reclaim of private-layout sandboxes (#6635 S2, #7172).
//!
//! Allocation is in `rsid-store` (`git_worktree::private_layout`); the layout
//! types and the hardening of daemon git are in `rsid_core::sandbox_git`. A
//! private sandbox's `.git` config and hooks are worker-writable, so every git
//! command here either runs in the hub or carries the sandbox hardening, and
//! work that needs the sandbox's commits reads them from the hub after the
//! daemon ingests them ([`ingest_source`], [`ingest_source_locked`]). Every
//! ingest goes through `private_layout::publish_to_hub_verified`, the one way
//! worker objects enter a hub (hub #7467, #7439): canonical-hub check, fenced
//! scratch pack, symlink refusal, fsck and bound. Nothing here fetches from a
//! sandbox's `.git`.

use crate::error::{DaemonError, Result};
use crate::sandbox::git_worktree::private_layout::{
    IngestBound, PUBLISH_HUB_NOT_CANONICAL, publish_to_hub_verified, publish_to_hub_verified_locked,
};
use crate::sandbox::git_worktree::{capture_command_bounded_for, resolve_ref_locked};
use rsid_core::sandbox_git::{
    SandboxLayout, harden_command, hub_of_private, ingest_ref, layout_of, root_id, source_pin_ref,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(60);

fn git(cwd: &Path, args: &[&str], label: &str) -> Result<Output> {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args);
    harden_command(&mut command);
    capture_command_bounded_for(command, label, GIT_TIMEOUT)
}

fn git_ok(cwd: &Path, args: &[&str], label: &str) -> Result<()> {
    let output = git(cwd, args, label)?;
    if output.status.success() {
        return Ok(());
    }
    Err(DaemonError::Process(format!(
        "`{label}` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Hub #7467: the sandbox's ref files are worker-writable. A worker that
/// replaces its `HEAD`, `packed-refs`, a directory under `refs/` or a ref file
/// with a symlink into a sibling's `.git` would have daemon git resolve the
/// sibling's tip for it, so none of them may be a symlink. `reference` is
/// `HEAD`, a full `refs/...` name or a commit id (nothing more to check).
fn refuse_symlinked_ref(root: &Path, reference: &str) -> Result<()> {
    let git_dir = root.join(".git");
    let mut paths = vec![
        git_dir.clone(),
        git_dir.join("HEAD"),
        git_dir.join("packed-refs"),
    ];
    if reference.starts_with("refs/") {
        let mut path = git_dir;
        for part in reference.split('/') {
            path.push(part);
            paths.push(path.clone());
        }
    }
    match paths.iter().find(|path| {
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
    }) {
        Some(path) => Err(DaemonError::Process(format!(
            "private sandbox ref path {} is a symlink; the daemon resolves no ref through it",
            path.display()
        ))),
        None => Ok(()),
    }
}

/// [`refuse_symlinked_ref`] for `reference` and, when it is `HEAD`, the ref
/// `HEAD` names.
fn refuse_symlinked_resolution(root: &Path, reference: &str) -> Result<()> {
    refuse_symlinked_ref(root, reference)?;
    if reference == "HEAD" {
        head_ref(root)?;
    }
    Ok(())
}

/// The commit `reference` names in the private sandbox at `root`, if any.
pub fn ref_commit(root: &Path, reference: &str) -> Result<Option<String>> {
    refuse_symlinked_resolution(root, reference)?;
    let spec = format!("{reference}^{{commit}}");
    let output = git(
        root,
        &["rev-parse", "--verify", "--quiet", &spec],
        "read sandbox ref",
    )?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string()))
}

/// The ref `HEAD` of the private sandbox at `root` points at.
/// Its target is checked like the ref itself ([`refuse_symlinked_ref`]).
pub fn head_ref(root: &Path) -> Result<Option<String>> {
    refuse_symlinked_ref(root, "HEAD")?;
    let output = git(root, &["symbolic-ref", "-q", "HEAD"], "read sandbox HEAD")?;
    let target = output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string());
    if let Some(target) = &target {
        refuse_symlinked_ref(root, target)?;
    }
    Ok(target)
}

/// Ingest `commit` of the private sandbox at `root` into `hub`, the custody's
/// canonical repository (the merge queue's and the operator land's session
/// checkout), so the daemon and the merge queue read it from the hub's object
/// store and never run git in the sandbox repository. Returns the hub ref now
/// holding it. The caller must not hold the hub's repository mutation lock.
///
/// The ingest is `publish_to_hub_verified` with one publication's bound
/// (hub #7467): a sandbox whose alternates name another store, whose store is a
/// symlink, whose hub is not `hub`, or whose commit is over the bound or fails
/// fsck is refused with that ingest's typed code, and nothing is fetched.
///
/// # Errors
/// The ingest's refusal (`publish_hub_not_canonical`, `ingest_too_large`,
/// `ingest_malformed`, ...), or a sandbox that names no hub.
pub fn ingest_source(hub: &Path, root: &Path, commit: &str) -> Result<String> {
    let published = publish_to_hub_verified(root, commit, hub, IngestBound::default())?;
    ingested_ref(hub, root, commit, published)
}

/// [`ingest_source`] for a caller that holds the hub's repository mutation lock
/// (the archive purge).
///
/// # Errors
/// Those of [`ingest_source`].
pub fn ingest_source_locked(hub: &Path, root: &Path, commit: &str) -> Result<String> {
    let published = publish_to_hub_verified_locked(root, commit, hub, IngestBound::default())?;
    ingested_ref(hub, root, commit, published)
}

/// The typed refusal of a private sandbox whose alternates prove no single hub
/// (missing, or naming more than one store): nothing is ingested into `hub`.
fn no_single_hub(root: &Path, hub: &Path) -> DaemonError {
    DaemonError::Process(format!(
        "{PUBLISH_HUB_NOT_CANONICAL}: private sandbox {} names no single hub (its alternates are \
         missing or name more than one store); nothing was ingested into {}",
        root.display(),
        hub.display()
    ))
}

/// The hub ref an ingest of `commit` from `root` left, checked to hold it.
fn ingested_ref(
    hub: &Path,
    root: &Path,
    commit: &str,
    published: Option<PathBuf>,
) -> Result<String> {
    let id = root_id(root)
        .ok_or_else(|| DaemonError::InvalidParam("sandbox root is not named by its UUID".into()))?;
    let Some(hub_dir) = published else {
        return Err(no_single_hub(root, hub));
    };
    let reference = ingest_ref(id);
    if resolve_ref_locked(&hub_dir, &reference)?.as_deref() != Some(commit) {
        return Err(DaemonError::Process(
            "ingested sandbox source does not match the requested commit".into(),
        ));
    }
    Ok(reference)
}

/// Where a new sandbox is allocated from when the requested `origin` is itself
/// a private sandbox (a manager successor forks its predecessor's tree): the
/// hub, after the requested source has been ingested there. The clone is always
/// of the hub, so no sandbox's alternates ever name another sandbox that reclaim
/// can remove. Any other origin is returned unchanged. `canonical_repo` is the
/// project repository the successor belongs to (the launch's working
/// directory); the hub the predecessor's alternates name must be exactly it
/// (#7445), so a worker-built fake hub never becomes the successor's origin.
pub fn hub_origin_for_allocation(
    origin: &Path,
    source: &str,
    canonical_repo: &Path,
) -> Result<(PathBuf, String)> {
    // A UUID-named root with its own `.git` is a private sandbox even when its
    // alternates are gone or name more than one store (#7467): it is refused
    // below, never cloned from directly.
    let private = root_id(origin).is_some() && layout_of(origin) == Some(SandboxLayout::Private);
    match (private, hub_of_private(origin)) {
        (false, None) => return Ok((origin.to_path_buf(), source.to_owned())),
        (true, None) => return Err(no_single_hub(origin, canonical_repo)),
        (_, Some(_)) => {}
    }
    refuse_symlinked_resolution(origin, source)?;
    let spec = format!("{source}^{{commit}}");
    let output = git(
        origin,
        &["rev-parse", "--verify", &spec],
        "resolve sandbox source",
    )?;
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || commit.is_empty() {
        return Err(DaemonError::InvalidParam(format!(
            "sandbox source commit is unavailable: {source}"
        )));
    }
    // Hub #7439: fsck-checked and bounded like a worker's own publication.
    let hub = publish_to_hub_verified(origin, &commit, canonical_repo, IngestBound::default())?
        .ok_or_else(|| no_single_hub(origin, canonical_repo))?;
    Ok((hub, commit))
}

/// Drop the hub refs held for sandbox `id`. Absent refs are fine.
pub fn drop_pins_locked(hub: &Path, id: uuid::Uuid) -> Result<()> {
    for reference in [source_pin_ref(id), ingest_ref(id)] {
        if resolve_ref_locked(hub, &reference)?.is_some() {
            git_ok(
                hub,
                &["update-ref", "-d", &reference],
                "drop sandbox hub ref",
            )?;
        }
        if resolve_ref_locked(hub, &reference)?.is_some() {
            return Err(DaemonError::Process(
                "sandbox hub ref is still present after deletion".into(),
            ));
        }
    }
    Ok(())
}

/// Remove a private sandbox the caller proved clean and unheld, and drop its
/// hub refs. The root must be named by a UUID, not be a symlink, and have a
/// `.git` directory.
pub fn remove_private_sandbox_locked(hub: &Path, root: &Path) -> Result<()> {
    let id = root_id(root)
        .ok_or_else(|| DaemonError::Process("sandbox root is not named by its UUID".into()))?;
    if layout_of(root) != Some(SandboxLayout::Private)
        || std::fs::symlink_metadata(root)?.file_type().is_symlink()
    {
        return Err(DaemonError::Process(
            "sandbox root is not a private-layout sandbox".into(),
        ));
    }
    std::fs::remove_dir_all(root)?;
    drop_pins_locked(hub, id)
}

#[cfg(test)]
#[path = "sandbox_private_tests.rs"]
mod tests;
