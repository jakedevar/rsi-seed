//! #8741: the branch prefix a project's sandboxes use (`<prefix>/<session uuid>`), for repositories whose rulesets restrict branch names.

use std::path::Path;
use std::sync::OnceLock;

pub use rsi_common::branch_prefix::{
    DEFAULT_BRANCH_PREFIX, branch_component_is_plain, branch_prefix_is_valid,
};

pub type BranchPrefixResolver = fn(&Path) -> Option<String>;

static RESOLVER: OnceLock<BranchPrefixResolver> = OnceLock::new();

pub fn install_branch_prefix_resolver(resolver: BranchPrefixResolver) {
    let _ = RESOLVER.set(resolver);
}

pub fn prefix_shadows_branch(prefix: &str, branch: &str) -> bool {
    let nests_under = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    prefix == branch || nests_under(branch, prefix) || nests_under(prefix, branch)
}

pub fn branch_prefix_for(origin: &Path) -> String {
    RESOLVER
        .get()
        .and_then(|resolve| resolve(origin))
        .filter(|prefix| branch_prefix_is_valid(prefix))
        .unwrap_or_else(|| DEFAULT_BRANCH_PREFIX.to_string())
}

pub fn branch_is_sandbox_branch(origin: &Path, branch: &str) -> bool {
    let project = branch_prefix_for(origin);
    [DEFAULT_BRANCH_PREFIX, project.as_str()]
        .into_iter()
        .any(|prefix| {
            branch
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(branch_component_is_plain)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_non_protected_prefix_is_a_valid_branch_prefix_8741() {
        for valid in ["rsi", "acme", "acme/bot", "a/b/c", "team_1.x"] {
            assert!(branch_prefix_is_valid(valid), "{valid}");
        }
        for invalid in [
            "",
            "/",
            "a//b",
            "a/b/c/d",
            "main",
            "rolling",
            "HEAD",
            "refs/heads",
            ".hid",
            "-x",
            "a/..",
            "x.lock",
            "has space",
            "a/",
            "/a",
            "acme.",
            "acme/bot.",
            "seed/x",
            "seed/75ad15af-4442-5a3a-bc63-94e778ee5c5e",
            "75ad15af-4442-5a3a-bc63-94e778ee5c5e",
            "acme/75ad15af-4442-5a3a-bc63-94e778ee5c5e",
            "acme/75ad15af44425a3abc6394e778ee5c5e",
        ] {
            assert!(!branch_prefix_is_valid(invalid), "{invalid:?}");
        }
        assert!(!branch_prefix_is_valid(&"a".repeat(65)));
    }

    #[test]
    fn a_prefix_shadows_a_branch_it_equals_nests_under_or_contains_8741() {
        for (prefix, branch) in [
            ("develop", "develop"),
            ("acme", "acme/rolling"),
            ("acme/rolling", "acme"),
            ("trunk/bots", "trunk"),
        ] {
            assert!(prefix_shadows_branch(prefix, branch), "{prefix} {branch}");
        }
        for (prefix, branch) in [
            ("acme", "acmex"),
            ("dev", "develop"),
            ("acme/bot", "acme/bots"),
        ] {
            assert!(!prefix_shadows_branch(prefix, branch), "{prefix} {branch}");
        }
    }

    #[test]
    fn a_sandbox_branch_component_never_ends_in_a_dot_8741() {
        let origin = Path::new("/no/such/repo");
        assert!(branch_is_sandbox_branch(origin, "seed/abc"));
        for branch in ["seed/abc.", "seed/abc.lock"] {
            assert!(!branch_is_sandbox_branch(origin, branch), "{branch}");
        }
    }

    #[test]
    fn an_unconfigured_origin_uses_rsi_and_a_sandbox_branch_is_one_plain_component_8741() {
        let origin = Path::new("/no/such/repo");
        assert_eq!(branch_prefix_for(origin), "seed");
        for (branch, expected) in [
            ("seed/abc", true),
            ("seed/a/b", false),
            ("seed/..", false),
            ("main", false),
            ("other/abc", false),
        ] {
            assert_eq!(
                branch_is_sandbox_branch(origin, branch),
                expected,
                "{branch}"
            );
        }
    }
}
