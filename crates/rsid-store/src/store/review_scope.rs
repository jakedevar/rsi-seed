#[cfg(test)]
mod tests {
    use rsid_core::review_scope::{REVIEW_SCOPE_FUNCTIONS, review_scope_note};
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn commit_file(dir: &Path, name: &str, content: &str) -> String {
        std::fs::write(dir.join(name), content).expect("write file");
        git(dir, &["add", name]);
        git(dir, &["commit", "-q", "-m", &format!("edit {name}")]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn repository() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().expect("fixture dir");
        let dir = root.path().join("repository");
        std::fs::create_dir(&dir).expect("repository dir");
        git(&dir, &["init", "-q", "-b", "main"]);
        commit_file(&dir, "base.txt", "base\n");
        (root, dir)
    }

    fn publish_rolling(dir: &Path, rev: &str) {
        git(dir, &["update-ref", "refs/remotes/origin/rolling", rev]);
    }

    fn run_scope(dir: &Path, rev: &str) -> String {
        let script = format!(
            "{}\nreview_scope {rev} origin/rolling 2>&1",
            REVIEW_SCOPE_FUNCTIONS
        );
        let output = Command::new("sh")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(["-c", &script])
            .output()
            .expect("sh runs");
        assert!(output.status.success(), "{script}");
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn unlanded_clean_source_shows_only_its_own_delta_1227() {
        let (_root, dir) = repository();
        git(&dir, &["switch", "-q", "-c", "source"]);
        let source = commit_file(&dir, "source_only.txt", "s\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "rolling_only.txt", "r\n");
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        assert!(out.contains("source_only.txt"), "{out}");
        assert!(out.contains("merge-tree delta"), "{out}");
        assert!(!out.contains("rolling_only.txt"), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn clean_path_prints_the_patch_and_the_frozen_endpoints_8276() {
        let (_root, dir) = repository();
        git(&dir, &["switch", "-q", "-c", "source"]);
        let source = commit_file(&dir, "source_only.txt", "source hunk line\n");
        git(&dir, &["switch", "-q", "main"]);
        let target = commit_file(&dir, "rolling_only.txt", "r\n");
        publish_rolling(&dir, "main");
        let tree = git(&dir, &["merge-tree", "--write-tree", &target, &source]);
        let out = run_scope(&dir, &source);
        assert!(
            out.contains(&format!("source {source} target {target}")),
            "{out}"
        );
        assert!(out.contains(&format!("synthesized tree: {tree}")), "{out}");
        assert!(out.contains(&format!("git diff {target} {tree}")), "{out}");
        assert!(out.contains("diff --git a/source_only.txt"), "{out}");
        assert!(out.contains("+source hunk line"), "{out}");
        assert!(!out.contains("rolling_only.txt"), "{out}");
        let patch = git(&dir, &["diff", &target, &tree]);
        assert!(out.contains(&patch), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn landed_path_prints_the_landing_merge_patch_8276() {
        let (_root, dir) = repository();
        git(&dir, &["switch", "-q", "-c", "source"]);
        let source = commit_file(&dir, "landed_source.txt", "landed hunk line\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "earlier_rolling.txt", "r\n");
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "land source", "source"],
        );
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        assert!(out.contains("diff --git a/landed_source.txt"), "{out}");
        assert!(out.contains("+landed hunk line"), "{out}");
        assert!(!out.contains("earlier_rolling.txt"), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn landed_source_shows_its_landing_merge_delta_not_an_empty_one_1227() {
        let (_root, dir) = repository();
        git(&dir, &["switch", "-q", "-c", "source"]);
        let source = commit_file(&dir, "landed_source.txt", "s\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "earlier_rolling.txt", "r\n");
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "land source", "source"],
        );
        commit_file(&dir, "later_rolling.txt", "l\n");
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        assert!(out.contains("scope: landed source"), "{out}");
        assert!(out.contains("landed_source.txt"), "{out}");
        assert!(!out.contains("earlier_rolling.txt"), "{out}");
        assert!(!out.contains("later_rolling.txt"), "{out}");
    }

    fn accepted_and_landing_sections(out: &str) -> (String, String) {
        let marker = "landing delta (publication evidence only";
        let at = out.find(marker).unwrap_or_else(|| panic!("{out}"));
        (out[..at].to_string(), out[at..].to_string())
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn multi_commit_source_landed_directly_keeps_the_whole_stack_with_a_later_landing_8273() {
        let (_root, dir) = repository();
        git(&dir, &["switch", "-q", "-c", "source"]);
        commit_file(&dir, "stack_first.txt", "1\n");
        commit_file(&dir, "stack_second.txt", "2\n");
        let source = commit_file(&dir, "stack_third.txt", "3\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "earlier_rolling.txt", "r\n");
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "land source", "source"],
        );
        commit_file(&dir, "later_rolling.txt", "l\n");
        git(&dir, &["switch", "-q", "-c", "other"]);
        commit_file(&dir, "later_landing.txt", "o\n");
        git(&dir, &["switch", "-q", "main"]);
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "later landing", "other"],
        );
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        let (accepted, landing) = accepted_and_landing_sections(&out);
        for file in ["stack_first.txt", "stack_second.txt", "stack_third.txt"] {
            assert!(accepted.contains(file), "{out}");
        }
        for file in [
            "earlier_rolling.txt",
            "later_rolling.txt",
            "later_landing.txt",
        ] {
            assert!(!accepted.contains(file), "{out}");
            assert!(!landing.contains(file), "{out}");
        }
        assert!(!out.contains("UNAVAILABLE"), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn source_landed_through_a_descendant_tip_stops_at_the_requested_sha_8273() {
        let (_root, dir) = repository();
        git(&dir, &["switch", "-q", "-c", "stack"]);
        commit_file(&dir, "accepted_one.txt", "1\n");
        let source = commit_file(&dir, "accepted_two.txt", "2\n");
        let descendant = commit_file(&dir, "dependent_only.txt", "d\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "earlier_rolling.txt", "r\n");
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "land dependent", "stack"],
        );
        commit_file(&dir, "later_rolling.txt", "l\n");
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        let (accepted, landing) = accepted_and_landing_sections(&out);
        assert!(!out.contains("UNAVAILABLE"), "{out}");
        assert!(!out.contains("the source is the rolling tip"), "{out}");
        assert!(accepted.contains("accepted_one.txt"), "{out}");
        assert!(accepted.contains("accepted_two.txt"), "{out}");
        assert!(accepted.contains(&descendant), "{out}");
        assert!(!accepted.contains("dependent_only.txt"), "{out}");
        assert!(landing.contains("dependent_only.txt"), "{out}");
        assert!(!accepted.contains("earlier_rolling.txt"), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn landing_delta_that_differs_from_the_accepted_patch_is_reported_separately_8273() {
        let (_root, dir) = repository();
        git(&dir, &["switch", "-q", "-c", "source"]);
        let source = commit_file(&dir, "shared_change.txt", "same\n");
        git(&dir, &["switch", "-q", "main"]);
        std::fs::write(dir.join("shared_change.txt"), "same\n").expect("write file");
        git(&dir, &["add", "shared_change.txt"]);
        git(&dir, &["commit", "-q", "-m", "rolling already has it"]);
        git(&dir, &["merge", "-q", "--no-ff", "--no-commit", "source"]);
        std::fs::write(dir.join("integration_only.txt"), "i\n").expect("write file");
        git(&dir, &["add", "integration_only.txt"]);
        git(
            &dir,
            &["commit", "-q", "-m", "land source with integration edit"],
        );
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        let (accepted, landing) = accepted_and_landing_sections(&out);
        assert!(accepted.contains("shared_change.txt"), "{out}");
        assert!(!accepted.contains("integration_only.txt"), "{out}");
        assert!(landing.contains("integration_only.txt"), "{out}");
        assert!(!landing.contains("shared_change.txt"), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn fast_forwarded_source_reports_no_historical_baseline_1227() {
        let (_root, dir) = repository();
        let source = commit_file(&dir, "fast_forwarded.txt", "s\n");
        commit_file(&dir, "after.txt", "a\n");
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        assert!(out.contains("scope: UNAVAILABLE"), "{out}");
        assert!(out.contains("none is inferred"), "{out}");
        assert!(!out.contains("fast_forwarded.txt |"), "{out}");
        assert!(!out.contains("after.txt |"), "{out}");
        let tip = run_scope(&dir, "main");
        assert!(tip.contains("scope: UNAVAILABLE"), "{tip}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn conflicting_source_with_merged_rolling_lists_only_its_own_commits_1227() {
        let (_root, dir) = repository();
        commit_file(&dir, "shared.txt", "one\n");
        git(&dir, &["switch", "-q", "-c", "source"]);
        commit_file(&dir, "source_first.txt", "s\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "merged_rolling.txt", "m\n");
        git(&dir, &["switch", "-q", "source"]);
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "merge rolling", "main"],
        );
        let source = commit_file(&dir, "shared.txt", "source side\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "shared.txt", "rolling side\n");
        commit_file(&dir, "newer_rolling.txt", "n\n");
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        assert!(out.contains("merge-tree FAILED"), "{out}");
        assert!(out.contains("source_first.txt"), "{out}");
        assert!(out.contains("shared.txt"), "{out}");
        assert!(!out.contains("merged_rolling.txt"), "{out}");
        assert!(!out.contains("newer_rolling.txt"), "{out}");
        let merge = git(&dir, &["rev-parse", &format!("{source}^")]);
        assert!(out.contains(&merge), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn unrelated_histories_report_unavailable_not_a_conflict_8275() {
        let (_root, dir) = repository();
        git(&dir, &["switch", "-q", "--orphan", "unrelated"]);
        commit_file(&dir, "unrelated_root.txt", "u\n");
        let source = commit_file(&dir, "unrelated_tip.txt", "t\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "rolling_only.txt", "r\n");
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        assert!(out.contains("scope: UNAVAILABLE"), "{out}");
        assert!(out.contains("git merge-tree failed with exit 128"), "{out}");
        assert!(out.contains("unrelated histories"), "{out}");
        assert!(!out.contains("merge-tree FAILED"), "{out}");
        assert!(!out.contains("unrelated_root.txt"), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn conflicting_source_shows_a_historical_resolution_that_picked_rollings_side_8274() {
        let (_root, dir) = repository();
        commit_file(&dir, "shared.txt", "one\n");
        commit_file(&dir, "conflict.txt", "base\n");
        git(&dir, &["switch", "-q", "-c", "source"]);
        commit_file(&dir, "shared.txt", "source-side edit\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "shared.txt", "rolling-side edit\n");
        git(&dir, &["switch", "-q", "source"]);
        let merge_status = Command::new("git")
            .current_dir(&dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .args(["merge", "--no-ff", "-q", "-m", "merge rolling", "main"])
            .output()
            .expect("git merge runs");
        assert!(!merge_status.status.success(), "the merge must conflict");
        std::fs::write(dir.join("shared.txt"), "rolling-side edit\n").expect("resolve");
        git(&dir, &["add", "shared.txt"]);
        git(&dir, &["commit", "-q", "-m", "merge rolling"]);
        git(&dir, &["rev-parse", "--verify", "HEAD^2"]);
        let merge = git(&dir, &["rev-parse", "HEAD"]);
        let source = commit_file(&dir, "conflict.txt", "source side\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "conflict.txt", "rolling side\n");
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        assert!(out.contains("merge-tree FAILED"), "{out}");
        assert!(out.contains(&format!("resolution of {merge}")), "{out}");
        assert!(out.contains("-source-side edit"), "{out}");
        assert!(!out.contains("UNAVAILABLE"), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn missing_commit_reports_unavailable_before_the_ancestry_check_8275() {
        let (_root, dir) = repository();
        publish_rolling(&dir, "main");
        let missing = "d".repeat(40);
        let out = run_scope(&dir, &missing);
        assert!(out.contains("scope: UNAVAILABLE"), "{out}");
        assert!(out.contains("does not resolve to a commit"), "{out}");
        assert!(!out.contains("merge-tree FAILED"), "{out}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn conflicting_source_with_an_octopus_merge_states_the_resolution_view_limit_8274() {
        let (_root, dir) = repository();
        commit_file(&dir, "conflict.txt", "base\n");
        git(&dir, &["switch", "-q", "-c", "side_a"]);
        commit_file(&dir, "a.txt", "a\n");
        git(&dir, &["switch", "-q", "main"]);
        git(&dir, &["switch", "-q", "-c", "side_b"]);
        commit_file(&dir, "b.txt", "b\n");
        git(&dir, &["switch", "-q", "main"]);
        git(&dir, &["switch", "-q", "-c", "source"]);
        commit_file(&dir, "s.txt", "s\n");
        git(
            &dir,
            &[
                "merge", "-q", "--no-ff", "-m", "octopus", "side_a", "side_b",
            ],
        );
        let merge = git(&dir, &["rev-parse", "HEAD"]);
        assert_eq!(
            git(&dir, &["rev-list", "--parents", "-n", "1", &merge])
                .split(' ')
                .count(),
            4
        );
        let source = commit_file(&dir, "conflict.txt", "source side\n");
        git(&dir, &["switch", "-q", "main"]);
        commit_file(&dir, "conflict.txt", "rolling side\n");
        publish_rolling(&dir, "main");
        let out = run_scope(&dir, &source);
        assert!(out.contains("merge-tree FAILED"), "{out}");
        assert!(
            out.contains(&format!(
                "resolution view UNAVAILABLE: merge {merge} is not a two-parent merge"
            )),
            "{out}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn scope_note_states_the_cases_and_limits_1227() {
        let sha = "c".repeat(40);
        let note = review_scope_note(&sha);
        for expected in [
            format!("review_scope {sha} origin/rolling"),
            "git merge-tree --write-tree".to_string(),
            "scope: UNAVAILABLE".to_string(),
            "never substitute a guessed baseline".to_string(),
            "git show --remerge-diff".to_string(),
            "resolution view UNAVAILABLE".to_string(),
            "merge-tree refusing unrelated histories (exit 128)".to_string(),
            format!("the three-dot form `git diff origin/rolling...{sha}`"),
            "Do not report such hunks as source changes.".to_string(),
        ] {
            assert!(note.contains(&expected), "{expected}: {note}");
        }
    }
}
