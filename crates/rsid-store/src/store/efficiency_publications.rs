pub use rsid_core::efficiency_publications::percentile;

#[cfg(test)]
pub mod tests {
    use chrono::{DateTime, Utc};
    use rsid_core::efficiency_publications::{ROLLING_REF, read_publications};
    use std::path::Path;
    use std::process::Command;

    pub(crate) fn git(repo: &Path, date: &str, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(repo)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    pub(crate) fn commit(repo: &Path, date: &str, name: &str) -> String {
        std::fs::write(repo.join(name), name).unwrap();
        git(repo, date, &["add", name]);
        git(repo, date, &["commit", "-q", "-m", name]);
        git(repo, date, &["rev-parse", "HEAD"])
    }

    /// Commits authored in 2020, published (fetched) on 2026-09-28: the
    /// first-parent committer-time count of 2026-09-28 is zero while the
    /// reflog records two publications of 2 and 1 steps.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn fast_forward_publications_count_steps_by_observation_time() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, "1577836800 +0000", &["init", "-q", "-b", "rolling"]);
        let base = commit(repo, "1577836800 +0000", "base");
        git(
            repo,
            "1790586000 +0000", // 2026-09-28T09:00:00Z
            &["update-ref", "--create-reflog", ROLLING_REF, &base],
        );
        commit(repo, "1577836900 +0000", "one");
        let two = commit(repo, "1577837000 +0000", "two");
        git(
            repo,
            "1790589600 +0000", // 2026-09-28T10:00:00Z
            &["update-ref", ROLLING_REF, &two],
        );
        let three = commit(repo, "1577837100 +0000", "three");
        git(
            repo,
            "1790683200 +0000", // 2026-09-29T12:00:00Z
            &["update-ref", ROLLING_REF, &three],
        );

        let day_start = DateTime::parse_from_rfc3339("2026-09-28T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let day_end = day_start + chrono::Duration::days(1);
        let day = read_publications(repo, day_start, day_end).unwrap();
        assert_eq!(day.len(), 1);
        assert_eq!(day[0].new_tip, two);
        assert_eq!(day[0].steps.len(), 2);
        assert!(
            day[0]
                .steps
                .iter()
                .all(|step| step.committer_time < day_start),
            "committer-time counting would see none of these steps"
        );

        let both = read_publications(repo, day_start, day_end + chrono::Duration::days(1)).unwrap();
        assert_eq!(
            both.iter().map(|p| p.steps.len()).collect::<Vec<_>>(),
            vec![2, 1]
        );
        // The window is exclusive at `to`.
        let exact = DateTime::from_timestamp(1790589600, 0).unwrap();
        assert!(
            read_publications(repo, day_start, exact)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn unreadable_repository_is_unknown_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        // A repository that never fetched `origin/rolling` has no record.
        git(
            dir.path(),
            "1577836800 +0000",
            &["init", "-q", "-b", "rolling"],
        );
        let now = Utc::now();
        assert_eq!(
            read_publications(dir.path(), now - chrono::Duration::days(1), now),
            None
        );
    }
}
