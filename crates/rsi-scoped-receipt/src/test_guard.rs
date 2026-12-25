// #8899: a runner builds or locates the real-guard tests' `seed-repo-guard` before the test phase.
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Output;

// #8899: the real-guard fixtures of `rsid` and `rsi-rolling-land` read the guard from here.
pub const ENV: &str = "SEED_TEST_REPO_GUARD";

// #8899: the typed reason of a test or runner that has no guard.
pub const UNAVAILABLE: &str = "repo_guard_unavailable";

// #8899: the packages whose tests run the real guard.
pub const PACKAGES: [&str; 3] = ["rsid", "rsid-jobs", "rsi-lander"];

// #8899: run in the tree under test, its last stdout line is that tree's guard.
pub const RESOLVE: [&str; 3] = ["sh", "scripts/repo-guard", "--bin"];

// #8917: with this set, `scripts/repo-guard --bin` only locates a prebuilt guard and never starts Cargo.
pub const LOCATE_ONLY: (&str, &str) = ("SEED_REPO_GUARD_IF_BUILT", "1");
// #8899: another repository, or a package without real-guard tests, needs no guard.
#[must_use]
pub fn needed(repo: &Path, package: &str) -> bool {
    PACKAGES.contains(&package) && has_guard_source(repo)
}

// #8899: the same question for a `cargo` argv, which may name several packages or the workspace.
#[must_use]
pub fn needed_by_cargo<S: AsRef<str>>(repo: &Path, args: &[S]) -> bool {
    let args: Vec<&str> = args
        .iter()
        .map(AsRef::as_ref)
        .take_while(|arg| *arg != "--")
        .collect();
    let selected = args.contains(&"--workspace")
        || args
            .windows(2)
            .any(|pair| matches!(pair[0], "-p" | "--package") && PACKAGES.contains(&pair[1]));
    selected && has_guard_source(repo)
}

fn has_guard_source(repo: &Path) -> bool {
    repo.join("scripts/repo-guard").is_file()
        && repo.join("crates/rsi-repo-guards/Cargo.toml").is_file()
}

// #8899: the guard `RESOLVE` printed, only when it is a file.
#[must_use]
pub fn resolved(stdout: &str) -> Option<PathBuf> {
    let path = PathBuf::from(stdout.lines().last()?.trim());
    path.is_file().then_some(path)
}

// #8917: the guard a runner named, when it named one.
pub fn named(named: Option<OsString>) -> Option<Result<PathBuf, String>> {
    let path = PathBuf::from(named.filter(|path| !path.is_empty())?);
    Some(if path.is_file() {
        Ok(path)
    } else {
        Err(format!(
            "{UNAVAILABLE}: {ENV} {} is not a file",
            path.display()
        ))
    })
}

// #8917: the guard a `LOCATE_ONLY` resolve of `scripts/repo-guard --bin` printed.
pub fn prebuilt(output: std::io::Result<Output>) -> Result<PathBuf, String> {
    let output =
        output.map_err(|error| format!("{UNAVAILABLE}: cannot run scripts/repo-guard: {error}"))?;
    resolved(&String::from_utf8_lossy(&output.stdout))
        .filter(|_| output.status.success())
        .ok_or_else(|| {
            format!(
                "{UNAVAILABLE}: {ENV} is unset and no prebuilt guard matches this checkout ({}); run `scripts/repo-guard --bin` first: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_real_guard_packages_of_a_guard_tree_need_it_8899() {
        let tree = std::env::temp_dir().join(format!("rsi-test-guard-8899-{}", std::process::id()));
        std::fs::create_dir_all(tree.join("scripts")).unwrap();
        std::fs::create_dir_all(tree.join("crates/rsi-repo-guards")).unwrap();
        std::fs::write(tree.join("scripts/repo-guard"), "").unwrap();
        std::fs::write(tree.join("crates/rsi-repo-guards/Cargo.toml"), "").unwrap();
        assert!(needed(&tree, "rsid"));
        assert!(needed(&tree, "rsi-lander"));
        assert!(needed(&tree, "rsid-jobs"));
        assert!(!needed(&tree, "rsi-common"));
        assert!(!needed(&tree.join("scripts"), "rsid"));
        assert!(needed_by_cargo(&tree, &["test", "-p", "rsid", "--lib"]));
        assert!(needed_by_cargo(&tree, &["nextest", "run", "--workspace"]));
        assert!(!needed_by_cargo(
            &tree,
            &["test", "-p", "rsi", "--", "-p", "rsid"]
        ));
        let guard = tree.join("scripts/repo-guard");
        let printed = format!("noise\n{}\n", guard.display());
        assert_eq!(resolved(&printed), Some(guard));
        assert_eq!(resolved("noise\n/nonexistent/guard\n"), None);
        std::fs::remove_dir_all(&tree).unwrap();
    }

    #[test]
    fn a_runner_named_guard_must_be_a_file_and_a_failed_resolve_is_typed_8917() {
        assert!(named(None).is_none());
        assert!(named(Some(OsString::new())).is_none());
        let missing = named(Some("/nonexistent/seed-repo-guard".into()))
            .unwrap()
            .unwrap_err();
        assert!(missing.starts_with("repo_guard_unavailable: "), "{missing}");
        let file = std::env::temp_dir().join(format!("rsi-test-guard-8917-{}", std::process::id()));
        std::fs::write(&file, "").unwrap();
        assert_eq!(named(Some(file.clone().into())), Some(Ok(file.clone())));
        std::fs::remove_file(&file).unwrap();
        let refused = prebuilt(Err(std::io::Error::other("no shell"))).unwrap_err();
        assert!(refused.starts_with("repo_guard_unavailable: "), "{refused}");
    }
}
