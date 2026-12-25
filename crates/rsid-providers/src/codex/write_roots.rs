//! Extra writable roots for a Codex `workspace-write` sandbox (#1202).
//!
//! `workspace-write` makes only the working directory writable. A sandbox
//! worktree keeps its Git administration outside it (`<repo>/.git/worktrees/<id>`
//! for the index, `HEAD`, `FETCH_HEAD`, and the shared `objects`, `refs` and
//! `logs` in the repository's common directory), and the build wrapper keeps
//! its slot state under `SEED_BUILD_SLOT_ROOT`. Without those paths a worker
//! can neither fetch nor commit and `seed-build-rustc` fails `rustc -vV`.
//!
//! The roots granted are exactly those: never the whole common directory
//! (its `config` and `hooks` stay read-only), never the home directory. The
//! Git pointer files live in the writable workspace, so nothing they say is
//! trusted on its own: the expected common directory comes from the daemon's
//! sandbox custody record (see [`git_write_roots`]).
//!
//! The authenticated root derivation lives in the `rsi-worker-fence` leaf
//! (`git_roots`, hub #6613), shared with the worker filesystem policy; this
//! module keeps the Codex `-c` rendering.

use std::path::PathBuf;

pub(super) use rsid_leaf::worker_fs_isolation::git_roots::{build_write_roots, git_write_roots};

/// The `-c` override that adds `roots` to `workspace-write`, or `None` when
/// there is nothing to add. Roots are rendered as TOML basic strings.
pub(super) fn writable_roots_override(roots: &[PathBuf]) -> Option<String> {
    if roots.is_empty() {
        return None;
    }
    let rendered: Vec<String> = roots
        .iter()
        .map(|path| {
            serde_json::to_string(&path.to_string_lossy()).unwrap_or_else(|_| "\"\"".into())
        })
        .collect();
    Some(format!(
        "sandbox_workspace_write.writable_roots=[{}]",
        rendered.join(",")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_renders_a_toml_array_or_nothing() {
        assert_eq!(writable_roots_override(&[]), None);
        assert_eq!(
            writable_roots_override(&[PathBuf::from("/a"), PathBuf::from("/b c")]).as_deref(),
            Some("sandbox_workspace_write.writable_roots=[\"/a\",\"/b c\"]")
        );
    }
}
