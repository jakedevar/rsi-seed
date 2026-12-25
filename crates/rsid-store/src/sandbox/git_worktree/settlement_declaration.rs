//! Per-project declaration of regenerable ignored output for source-worktree
//! settlement (hub #6663, follow-up of #6659).
//!
//! A project declares the collapsed ignored directories its own build leaves
//! behind in the `[settlement]` table of `.rsi/project.toml`:
//!
//! ```toml
//! [settlement]
//! build_output = ["build", "src-tauri/gen"]
//! install_directories = ["frontend/node_modules"]
//! ```
//!
//! The settlement observer reads the declaration from the committed profile of
//! the repository it settles (the canonical checkout's `HEAD` commit), never
//! from the worktree under observation, so a session cannot declare its own
//! root regenerable by editing its own checkout. A missing, oversized,
//! unreadable or invalid declaration reads as the empty one: fewer records are
//! accepted, so the root is dirty and retained, never more deletable than the
//! built-in records alone.
//!
//! The declaration is data for the audit only. It never runs project code and
//! it is not an operator setting: it ships with the project's own profile.
//!
//! The type, its bounds, the parser and the nested-repository look live in
//! `rsid_config::settlement_declaration` (store-free); this module only
//! supplies the bounded Git runner for the committed-profile read.

use super::run_git_bytes;
use rsid_config::settlement_declaration::SettlementDeclaration;
use std::path::Path;

/// The declaration committed at `origin`'s `HEAD` (the canonical checkout of
/// the repository being settled); every problem reads as the empty one.
pub(super) fn read_committed_declaration(origin: &Path) -> SettlementDeclaration {
    rsid_config::settlement_declaration::read_committed_declaration(|args| {
        run_git_bytes(origin, args, "read settlement declaration").ok()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use rsid_config::settlement_declaration::SETTLEMENT_PROFILE_PATH;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }

    fn repository(temp: &Path) -> std::path::PathBuf {
        let repository = temp.join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(&repository, &["config", "user.email", "audit@example.test"]);
        git(&repository, &["config", "user.name", "Audit Test"]);
        repository
    }

    /// Hub #6663: the declaration is the committed blob at `HEAD`; an
    /// uncommitted edit in the checkout and a committed symlinked profile
    /// both read as the empty declaration.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn committed_declaration_is_read_from_head_only_6663() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let repository = repository(temp.path());
        assert!(
            read_committed_declaration(&repository).is_empty(),
            "no commit"
        );

        std::fs::create_dir_all(repository.join(".rsi")).expect("profile directory");
        std::fs::write(
            repository.join(SETTLEMENT_PROFILE_PATH),
            "version = 1\n[settlement]\nbuild_output = ['build']\n",
        )
        .expect("profile");
        git(&repository, &["add", SETTLEMENT_PROFILE_PATH]);
        git(&repository, &["commit", "-qm", "declare"]);
        assert_eq!(
            read_committed_declaration(&repository).build_output,
            ["build"]
        );

        std::fs::write(
            repository.join(SETTLEMENT_PROFILE_PATH),
            "version = 1\n[settlement]\nbuild_output = ['build', 'work']\n",
        )
        .expect("uncommitted edit");
        assert_eq!(
            read_committed_declaration(&repository).build_output,
            ["build"],
            "the uncommitted edit is not read"
        );
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn committed_symlinked_profile_reads_as_empty_6663() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let repository = repository(temp.path());
        std::fs::create_dir_all(repository.join("real")).expect("target directory");
        std::fs::write(
            repository.join("real/project.toml"),
            "version = 1\n[settlement]\nbuild_output = ['build']\n",
        )
        .expect("profile");
        std::fs::create_dir_all(repository.join(".rsi")).expect("profile directory");
        std::os::unix::fs::symlink(
            "../real/project.toml",
            repository.join(SETTLEMENT_PROFILE_PATH),
        )
        .expect("profile symlink");
        git(&repository, &["add", "real", SETTLEMENT_PROFILE_PATH]);
        git(&repository, &["commit", "-qm", "symlinked profile"]);
        let declaration = read_committed_declaration(&repository);
        assert_eq!(declaration, SettlementDeclaration::default());
    }
}
