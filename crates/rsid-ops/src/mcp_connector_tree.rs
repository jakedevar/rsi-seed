use rsi_common::mcp_project::{MAX_PROJECT_MCP_FILE_BYTES, ProjectMcpSource};
use rsid_store::sandbox::git_worktree::git_command;
use std::path::Path;

// #8740: the tree a sandboxed worker is cut from; its declarations are read from git objects, never from the mutable checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchRevision {
    Rolling,
    Commit(String),
}

fn git_stdout(repo: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut command = git_command();
    command
        .arg("-C")
        .arg(repo)
        .arg("--no-optional-locks")
        .args(args)
        .stdin(std::process::Stdio::null());
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env_remove(key);
    }
    let output = command.output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn resolve_commit(repo: &Path, revision: &LaunchRevision) -> Option<String> {
    let candidates: Vec<String> = match revision {
        LaunchRevision::Commit(commit) => vec![commit.clone()],
        LaunchRevision::Rolling => vec![
            "refs/remotes/origin/rolling".to_owned(),
            "refs/heads/rolling".to_owned(),
        ],
    };
    candidates.into_iter().find_map(|candidate| {
        if !candidate.starts_with("refs/") && !valid_object_id(&candidate) {
            return None;
        }
        let spec = format!("{candidate}^{{commit}}");
        let out = git_stdout(repo, &["rev-parse", "--verify", "--quiet", &spec])?;
        let oid = String::from_utf8(out).ok()?.trim().to_owned();
        valid_object_id(&oid).then_some(oid)
    })
}

fn read_blob(repo: &Path, commit: &str, source: ProjectMcpSource) -> Option<Vec<u8>> {
    let listing = git_stdout(repo, &["ls-tree", "-z", commit, "--", source.file()])?;
    let entry = listing.split(|byte| *byte == 0).next()?;
    let meta = std::str::from_utf8(entry.split(|byte| *byte == b'\t').next()?).ok()?;
    let mut fields = meta.split(' ');
    let (mode, kind, oid) = (fields.next()?, fields.next()?, fields.next()?);
    if !matches!(mode, "100644" | "100755") || kind != "blob" || !valid_object_id(oid) {
        return None;
    }
    let size: u64 = String::from_utf8(git_stdout(repo, &["cat-file", "-s", oid])?)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if size > MAX_PROJECT_MCP_FILE_BYTES {
        return None;
    }
    git_stdout(repo, &["cat-file", "blob", oid])
}

pub(crate) fn materialize_revision(
    repo: &Path,
    revision: &LaunchRevision,
) -> Option<tempfile::TempDir> {
    let commit = resolve_commit(repo, revision)?;
    let dir = tempfile::tempdir().ok()?;
    for source in ProjectMcpSource::ALL {
        let Some(bytes) = read_blob(repo, &commit, source) else {
            continue;
        };
        let target = dir.path().join(source.file());
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        std::fs::write(target, bytes).ok()?;
    }
    Some(dir)
}

fn valid_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["symbolic-ref", "HEAD", "refs/heads/rolling"]);
        dir
    }

    fn commit(root: &Path) -> String {
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "fixture"]);
        git(root, &["rev-parse", "HEAD"])
    }

    fn mcp_json(root: &Path) -> Option<String> {
        std::fs::read_to_string(root.join(".mcp.json")).ok()
    }

    #[test]
    fn materializes_the_committed_declaration_for_rolling_and_for_a_pinned_commit() {
        let dir = repo();
        std::fs::write(dir.path().join(".mcp.json"), "{\"old\":1}").unwrap();
        let old = commit(dir.path());
        std::fs::write(dir.path().join(".mcp.json"), "{\"new\":1}").unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(dir.path().join(".codex/config.toml"), "a = 1\n").unwrap();
        commit(dir.path());
        std::fs::write(dir.path().join(".mcp.json"), "{\"dirty\":1}").unwrap();

        let rolling = materialize_revision(dir.path(), &LaunchRevision::Rolling).unwrap();
        assert_eq!(mcp_json(rolling.path()).as_deref(), Some("{\"new\":1}"));
        assert!(rolling.path().join(".codex/config.toml").is_file());
        let pinned = materialize_revision(dir.path(), &LaunchRevision::Commit(old)).unwrap();
        assert_eq!(mcp_json(pinned.path()).as_deref(), Some("{\"old\":1}"));
        assert!(!pinned.path().join(".codex").exists());
    }

    #[test]
    fn an_unresolvable_revision_or_non_repository_yields_no_tree() {
        let dir = repo();
        std::fs::write(dir.path().join(".mcp.json"), "{}").unwrap();
        commit(dir.path());
        assert!(
            materialize_revision(dir.path(), &LaunchRevision::Commit("0".repeat(40))).is_none()
        );
        assert!(
            materialize_revision(dir.path(), &LaunchRevision::Commit("not-a-commit".into()))
                .is_none()
        );
        let plain = tempfile::tempdir().unwrap();
        assert!(materialize_revision(plain.path(), &LaunchRevision::Rolling).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_committed_link_or_an_oversized_declaration_is_not_read() {
        let dir = repo();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("mcp.json"), "{\"secret\":1}").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("mcp.json"),
            dir.path().join(".mcp.json"),
        )
        .unwrap();
        std::fs::create_dir_all(outside.path().join("codex")).unwrap();
        std::fs::write(outside.path().join("codex/config.toml"), "a = 1\n").unwrap();
        std::os::unix::fs::symlink(outside.path().join("codex"), dir.path().join(".codex"))
            .unwrap();
        commit(dir.path());
        let tree = materialize_revision(dir.path(), &LaunchRevision::Rolling).unwrap();
        assert!(!tree.path().join(".mcp.json").exists());
        assert!(!tree.path().join(".codex").exists());

        let big = repo();
        let size = usize::try_from(MAX_PROJECT_MCP_FILE_BYTES).unwrap() + 1;
        std::fs::write(big.path().join(".mcp.json"), "x".repeat(size)).unwrap();
        commit(big.path());
        let tree = materialize_revision(big.path(), &LaunchRevision::Rolling).unwrap();
        assert!(!tree.path().join(".mcp.json").exists());
    }
}
