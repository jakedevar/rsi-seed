use crate::error::{DaemonError, Result};
use crate::pinned_remote;
use rsi_common::harness_manager_v2::canonical_git_oid;
use rsid_core::bounded_read::read_text_bounded_nofollow;
use rsid_core::sandbox_git::{
    SandboxLayout, alternates_name_origin, git_dir_redirect, layout_of,
    refuse_symlinked_components, refuse_symlinked_object_store, root_id,
};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const MAX_TEXT: usize = 16 * 1024;

pub struct Checkout<'a> {
    pub canonical_repo_dir: &'a str,
    pub sandbox_root: &'a str,
    pub allocation_id: Uuid,
    pub sandbox_branch: &'a str,
    pub repository_identity: &'a str,
    pub source_commit: &'a str,
}

pub trait ConsultGit: Sized {
    fn probe(canonical: &Path) -> Result<String>;
    fn open(hub: PathBuf, objects: PathBuf, hub_objects: &Path) -> Result<Self>;
    fn read(&self, args: &[&str], cap: usize) -> Result<String>;
}

fn unavailable() -> DaemonError {
    DaemonError::PolicyDenied("consult_source_unavailable".into())
}

fn limit() -> DaemonError {
    DaemonError::InvalidParam("consult_context_limit".into())
}

pub fn literal_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git"))
}

fn assigned_head(admin: &Path, common: &Path, branch: &str) -> Result<String> {
    let name = format!("refs/heads/{branch}");
    if !literal_path(&name)
        || read_text_bounded_nofollow(&admin.join("HEAD"), 4096)
            .map_err(|_| unavailable())?
            .trim()
            != format!("ref: {name}")
    {
        return Err(unavailable());
    }
    refuse_symlinked_components(common, &name).map_err(|_| unavailable())?;
    let oid = match read_text_bounded_nofollow(&common.join(&name), 128) {
        Ok(text) => text.trim().to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            read_text_bounded_nofollow(&common.join("packed-refs"), 8 << 20)
                .map_err(|_| unavailable())?
                .lines()
                .find_map(|line| {
                    let (oid, reference) = line.split_once(' ')?;
                    (reference == name).then(|| oid.to_owned())
                })
                .ok_or_else(unavailable)?
        }
        Err(_) => return Err(unavailable()),
    };
    canonical_git_oid(&oid)
        .then_some(oid)
        .ok_or_else(unavailable)
}

pub struct PinnedTree<G> {
    git: G,
    head: String,
    diff_base: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrackedText {
    pub executable: bool,
    pub text: String,
}

impl<G: ConsultGit> PinnedTree<G> {
    pub fn open(repo: &Path, custody: Option<Checkout<'_>>, needs_diff: bool) -> Result<Self> {
        let canonical = std::fs::canonicalize(repo).map_err(|_| unavailable())?;
        if !repo.is_absolute()
            || custody
                .as_ref()
                .is_some_and(|c| canonical != Path::new(c.canonical_repo_dir))
        {
            return Err(unavailable());
        }
        let text = G::probe(&canonical)?;
        let mut lines = text.lines();
        if lines.next().map(Path::new) != Some(&canonical) {
            return Err(unavailable());
        }
        let hub = std::fs::canonicalize(lines.next().ok_or_else(unavailable)?)
            .map_err(|_| unavailable())?;
        let repository_head = lines
            .next()
            .filter(|v| canonical_git_oid(v))
            .ok_or_else(unavailable)?;
        if lines.next().is_some() {
            return Err(unavailable());
        }
        let hub_objects = hub.join("objects");
        pinned_remote::refuse_foreign_alternates(&hub_objects).map_err(|_| unavailable())?;
        let (objects, head) = if let Some(custody) = &custody {
            let root = Path::new(custody.sandbox_root);
            if std::fs::canonicalize(root).ok().as_deref() != Some(root)
                || root_id(root) != Some(custody.allocation_id)
                || !canonical_git_oid(custody.source_commit)
            {
                return Err(unavailable());
            }
            let (admin, common) = match layout_of(root) {
                Some(SandboxLayout::Private) => {
                    let own = root.join(".git");
                    if !alternates_name_origin(root, &hub_objects)
                        || git_dir_redirect(&own).is_some()
                    {
                        return Err(unavailable());
                    }
                    refuse_symlinked_object_store(&own).map_err(|_| unavailable())?;
                    pinned_remote::refuse_foreign_alternates_of(&own.join("objects"), &canonical)
                        .map_err(|_| unavailable())?;
                    (own.clone(), own)
                }
                Some(SandboxLayout::Linked) => {
                    let relative = format!("worktrees/{}", custody.allocation_id);
                    refuse_symlinked_components(&hub, &relative).map_err(|_| unavailable())?;
                    let admin = hub.join(relative);
                    let forward = read_text_bounded_nofollow(&root.join(".git"), 4096)
                        .map_err(|_| unavailable())?;
                    if forward.trim_end().strip_prefix("gitdir: ").map(Path::new) != Some(&admin) {
                        return Err(unavailable());
                    }
                    let registered = read_text_bounded_nofollow(&admin.join("gitdir"), 4096)
                        .map_err(|_| unavailable())?;
                    if Path::new(registered.trim_end()) != root.join(".git") {
                        return Err(unavailable());
                    }
                    (admin, hub.clone())
                }
                None => return Err(unavailable()),
            };
            if common != Path::new(custody.repository_identity) {
                return Err(unavailable());
            }
            let head = assigned_head(&admin, &common, custody.sandbox_branch)?;
            (common.join("objects"), head)
        } else {
            (hub_objects.clone(), repository_head.to_owned())
        };
        if !canonical_git_oid(&head) {
            return Err(unavailable());
        }
        let git = G::open(hub, objects, &hub_objects)?;
        let mut tree = Self {
            git,
            head,
            diff_base: None,
        };
        if tree.git.read(&["cat-file", "-t", &tree.head], 64)? != "commit\n" {
            return Err(unavailable());
        }
        if let Some(custody) = &custody {
            if tree
                .git
                .read(&["cat-file", "-t", custody.source_commit], 64)?
                != "commit\n"
            {
                return Err(unavailable());
            }
            tree.git.read(
                &[
                    "merge-base",
                    "--is-ancestor",
                    custody.source_commit,
                    &tree.head,
                ],
                64,
            )?;
        }
        if needs_diff && let Some(custody) = custody {
            tree.diff_base = Some(custody.source_commit.to_owned());
        } else if needs_diff {
            let parent = tree
                .git
                .read(&["rev-parse", "--verify", &format!("{}^1", tree.head)], 128)?;
            let parent = parent.trim();
            if !canonical_git_oid(parent) {
                return Err(unavailable());
            }
            tree.diff_base = Some(parent.to_owned());
        }
        Ok(tree)
    }

    pub fn head(&self) -> &str {
        &self.head
    }
    pub fn diff_base(&self) -> Option<&str> {
        self.diff_base.as_deref()
    }

    fn file_at(&self, commit: &str, path: &str) -> Result<Option<TrackedText>> {
        if !literal_path(path) {
            return Err(unavailable());
        }
        let entry = self
            .git
            .read(&["ls-tree", "--full-tree", "-z", commit, "--", path], 1024)?;
        if entry.is_empty() {
            return Ok(None);
        }
        let (meta, name) = entry
            .strip_suffix('\0')
            .and_then(|line| line.split_once('\t'))
            .ok_or_else(unavailable)?;
        if name != path {
            return Err(unavailable());
        }
        let mut parts = meta.split(' ');
        let (Some(mode @ ("100644" | "100755")), Some("blob"), Some(oid), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(unavailable());
        };
        if !canonical_git_oid(oid) {
            return Err(unavailable());
        }
        let size: usize = self
            .git
            .read(&["cat-file", "-s", oid], 32)?
            .trim()
            .parse()
            .map_err(|_| unavailable())?;
        if size > MAX_TEXT {
            return Err(limit());
        }
        let text = self.git.read(&["cat-file", "blob", oid], MAX_TEXT)?;
        if text.len() != size || text.contains('\0') {
            return Err(unavailable());
        }
        Ok(Some(TrackedText {
            executable: mode == "100755",
            text,
        }))
    }

    pub fn file(&self, path: &str) -> Result<String> {
        Ok(self
            .file_at(&self.head, path)?
            .ok_or_else(unavailable)?
            .text)
    }

    pub fn changed_file(&self, path: &str) -> Result<(Option<TrackedText>, Option<TrackedText>)> {
        let before = self.file_at(self.diff_base.as_deref().ok_or_else(unavailable)?, path)?;
        let after = self.file_at(&self.head, path)?;
        if before.is_none() && after.is_none() {
            return Err(unavailable());
        }
        Ok((before, after))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_head_resolves_only_the_assigned_branch() {
        let directory = tempfile::tempdir().unwrap();
        let common = directory.path();
        let admin = common.join("worktrees/worker");
        std::fs::create_dir_all(&admin).unwrap();
        let assigned = "a".repeat(40);
        let sibling = "b".repeat(40);
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/seed/worker\n").unwrap();
        std::fs::write(
            common.join("packed-refs"),
            format!("{sibling} refs/heads/seed/worker-2\n{assigned} refs/heads/seed/worker\n"),
        )
        .unwrap();
        assert_eq!(
            assigned_head(&admin, common, "seed/worker").unwrap(),
            assigned
        );
        assert!(matches!(assigned_head(&admin, common, "seed/worker-2"),
            Err(DaemonError::PolicyDenied(code)) if code == "consult_source_unavailable"));
    }
}
