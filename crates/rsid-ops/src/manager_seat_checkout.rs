use crate::sandbox::git_worktree::{self, RollingBasePolicy, RollingBaseSelection};
use rsi_common::types::{Project, Session};
use std::path::Path;
use uuid::Uuid;

/// # Errors
/// Why the seat falls back to its previous source.
pub async fn published_seat_base(
    canonical_repo: &Path,
    session_id: Uuid,
) -> Result<RollingBaseSelection, String> {
    seat_base(canonical_repo, session_id, rsid_core::offline::is_offline())
        .await
        .inspect_err(|reason| {
            tracing::warn!(%session_id, %reason, "manager seat keeps its previous source");
        })
}

// #8756: keep an off-branch plumbing handoff commit out of the successor's fallback checkout and hub ingest.
/// # Errors
pub fn successor_fallback_commit(
    origin: &Path,
    handoff_commit: &str,
) -> crate::error::Result<(String, bool)> {
    // #8756: an unborn HEAD names no branch tip, so the verified handoff commit stays the source.
    if let Some(branch) = git_worktree::observe_head_branch_bounded(origin)?
        && git_worktree::resolve_ref_locked(origin, &branch)?.is_none()
    {
        return Ok((handoff_commit.to_owned(), true));
    }
    let head = git_worktree::observe_head_bounded(origin)?;
    if handoff_commit == head || git_worktree::is_ancestor_locked(origin, handoff_commit, &head)? {
        Ok((handoff_commit.to_owned(), true))
    } else {
        Ok((head, false))
    }
}

// #8637: a seat reads its instructions from disk, so it starts at the published tip when one resolves.
async fn seat_base(
    canonical_repo: &Path,
    session_id: Uuid,
    offline: bool,
) -> Result<RollingBaseSelection, String> {
    if offline {
        return Err("the daemon is offline".into());
    }
    let origin = canonical_repo.to_path_buf();
    let resolved = tokio::task::spawn_blocking(
        move || -> crate::error::Result<Option<RollingBaseSelection>> {
            let selection = git_worktree::fresh_rolling_base(
                &origin,
                session_id,
                String::new(),
                RollingBasePolicy::PublishedTip,
            )?;
            // #8736: accept published rolling or a published declared integration branch, never a default-branch fallback.
            if selection.is_published_integration_tip() {
                return Ok(Some(selection));
            }
            selection.allocate_with_cleanup(|_| Ok(None))
        },
    )
    .await;
    match resolved {
        Ok(Ok(Some(selection))) => Ok(selection),
        Ok(Ok(None)) => Err("origin publishes no integration branch".into()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(format!("its resolution did not finish: {error}")),
    }
}

// #3315: no git ever runs in `$HOME` for a home seat.
fn is_home_seat(seat: &Session) -> bool {
    seat.project_id.is_some_and(Project::is_home_id)
        || dirs::home_dir().is_some_and(|home| home == seat.working_dir)
}

pub async fn seat_lag(seat: &Session) -> Option<u64> {
    if is_home_seat(seat) {
        return None;
    }
    let checkout = seat.sandbox_root.as_deref().unwrap_or(&seat.working_dir);
    behind_rolling(&seat.working_dir, checkout)
        .await
        .filter(|count| *count > 0)
}

async fn behind_rolling(canonical_repo: &Path, checkout: &Path) -> Option<u64> {
    lag(canonical_repo, checkout, rsid_core::offline::is_offline()).await
}

async fn lag(canonical_repo: &Path, checkout: &Path, offline: bool) -> Option<u64> {
    let canonical_repo = canonical_repo.to_path_buf();
    let checkout = checkout.to_path_buf();
    tokio::task::spawn_blocking(move || {
        // #8637: another host moves rolling without moving this repository's tracking ref.
        if !offline
            && let Err(error) = git_worktree::refresh_published_rolling_tracking(&canonical_repo)
        {
            tracing::debug!(%error, "manager seat reads the cached rolling ref");
        }
        git_worktree::commits_behind_published_rolling(&canonical_repo, &checkout)
    })
    .await
    .ok()
    .flatten()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatHandoffSource {
    OnBranch(String),
    RefAnchored {
        handoff_commit: String,
        branch_head: String,
    },
}

// #8637: `handoff` is set only for a succession; `fallback` explains why the seat kept its previous source.
pub async fn seat_start_notice(
    handoff: Option<&SeatHandoffSource>,
    fallback: Option<&str>,
    source_commit: &str,
    canonical_repo: &Path,
    checkout: &Path,
) -> String {
    if let Some(reason) = fallback {
        let behind = behind_rolling(canonical_repo, checkout)
            .await
            .map_or_else(|| "unknown".to_string(), |count| count.to_string());
        // #9171: a project that declares another integration branch merges that branch, not rolling.
        let repo = canonical_repo.to_path_buf();
        let declared = tokio::task::spawn_blocking(move || {
            git_worktree::cached_declared_integration_branch(&repo)
        })
        .await
        .ok()
        .flatten()
        .filter(|branch| branch != "rolling");
        let advice = match declared {
            Some(branch) => format!(
                "This project declares the integration branch {branch} in .rsi/project.toml: fetch \
                 and merge origin/{branch} (not rolling) before you rely on the instructions on disk."
            ),
            None => {
                "If this project publishes rolling, fetch and merge origin/rolling before you rely \
                     on the instructions on disk."
                    .to_owned()
            }
        };
        return format!(
            "\n\nSeat checkout fallback: the published integration tip was unavailable ({reason}), so your \
             sandbox starts at its previous source {source_commit}.\n\
             seat_checkout_behind_rolling: {behind}\n\
             {advice}\n"
        );
    }
    match handoff {
        None => String::new(),
        Some(SeatHandoffSource::OnBranch(handoff)) => format!(
            "\n\nSeat checkout: your sandbox starts at the published integration tip {source_commit}. \
             The predecessor's handoff commit {handoff} is not in your tree; the handoff above \
             is its full text, and `git log {source_commit}..{handoff}` lists what else its \
             branch held.\n"
        ),
        Some(SeatHandoffSource::RefAnchored {
            handoff_commit,
            branch_head,
        }) => format!(
            "\n\nSeat checkout: your sandbox starts at the published integration tip {source_commit}. \
             The predecessor's handoff {handoff_commit} was anchored at its private ref (not on \
             its branch); the handoff above is its full text, and `git log \
             {source_commit}..{branch_head}` lists what its branch held.\n"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SeatHandoffSource, behind_rolling, lag, published_seat_base, seat_base, seat_start_notice,
    };
    use std::path::Path;
    use uuid::Uuid;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Seat",
                "-c",
                "user.email=seat@example.invalid",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn checkout_one_commit_behind() -> (tempfile::TempDir, tempfile::TempDir, String) {
        let remote = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "-q", "--bare"]);
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(
            repo.path(),
            &["commit", "-q", "--allow-empty", "-m", "fork"],
        );
        let tip = git(
            repo.path(),
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "published",
            ],
        );
        let url = remote.path().to_str().unwrap().to_owned();
        git(repo.path(), &["remote", "add", "origin", &url]);
        git(
            repo.path(),
            &["push", "-q", "origin", &format!("{tip}:refs/heads/rolling")],
        );
        (remote, repo, tip)
    }

    fn advance_rolling_on_another_host(remote: &Path, tip: &str) -> String {
        let next = git(
            remote,
            &[
                "commit-tree",
                &format!("{tip}^{{tree}}"),
                "-p",
                tip,
                "-m",
                "landed elsewhere",
            ],
        );
        git(remote, &["update-ref", "refs/heads/rolling", &next]);
        next
    }

    #[tokio::test]
    async fn a_seat_base_is_the_published_tip_whatever_is_checked_out_8637() {
        let (_remote, repo, tip) = checkout_one_commit_behind();
        let selection = published_seat_base(repo.path(), Uuid::new_v4())
            .await
            .unwrap();
        let base = selection
            .allocate_with_cleanup(|commit| Ok(commit.to_owned()))
            .unwrap();
        assert_eq!(base, tip);
    }

    #[tokio::test]
    async fn an_offline_seat_keeps_its_source_and_reads_only_the_cached_ref_8637() {
        let (remote, repo, tip) = checkout_one_commit_behind();
        advance_rolling_on_another_host(remote.path(), &tip);
        assert!(seat_base(repo.path(), Uuid::new_v4(), true).await.is_err());
        assert_eq!(lag(repo.path(), repo.path(), true).await, Some(1));
        assert_eq!(
            git(repo.path(), &["rev-parse", "refs/remotes/origin/rolling"]),
            tip
        );
    }

    #[tokio::test]
    async fn a_remote_that_publishes_no_rolling_keeps_the_seat_source_8637() {
        let (remote, repo, tip) = checkout_one_commit_behind();
        git(remote.path(), &["update-ref", "refs/heads/main", &tip]);
        git(remote.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(remote.path(), &["update-ref", "-d", "refs/heads/rolling"]);
        assert!(
            published_seat_base(repo.path(), Uuid::new_v4())
                .await
                .is_err()
        );
        assert_eq!(
            git(
                repo.path(),
                &["for-each-ref", "--format=%(refname)", "refs/rsi"]
            ),
            ""
        );
    }

    #[tokio::test]
    async fn a_seat_base_uses_declared_integration_branch_when_both_branches_published_8736() {
        let remote = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        git(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(repo.path().join(".rsi")).unwrap();
        std::fs::write(
            repo.path().join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"develop\"\nmode = \"queue\"\n",
        )
        .unwrap();
        git(repo.path(), &["add", ".rsi/project.toml"]);
        git(repo.path(), &["commit", "-q", "-m", "declare develop"]);
        let main_tip = git(repo.path(), &["rev-parse", "HEAD"]);
        let rolling_tip = git(
            repo.path(),
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                &main_tip,
                "-m",
                "published rolling",
            ],
        );
        let develop_tip = git(
            repo.path(),
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                &main_tip,
                "-m",
                "published develop",
            ],
        );
        assert_ne!(rolling_tip, develop_tip);
        let url = remote.path().to_str().unwrap().to_owned();
        git(repo.path(), &["remote", "add", "origin", &url]);
        git(
            repo.path(),
            &[
                "push",
                "-q",
                "origin",
                &format!("{main_tip}:refs/heads/main"),
            ],
        );
        git(
            repo.path(),
            &[
                "push",
                "-q",
                "origin",
                &format!("{rolling_tip}:refs/heads/rolling"),
            ],
        );
        git(
            repo.path(),
            &[
                "push",
                "-q",
                "origin",
                &format!("{develop_tip}:refs/heads/develop"),
            ],
        );

        let selection = published_seat_base(repo.path(), Uuid::new_v4())
            .await
            .unwrap();
        assert_eq!(
            selection.published,
            Some(("refs/heads/develop".into(), None))
        );
        let base = selection
            .allocate_with_cleanup(|commit| Ok(commit.to_owned()))
            .unwrap();
        assert_eq!(base, develop_tip);
        assert_eq!(
            git(
                repo.path(),
                &["for-each-ref", "--format=%(refname)", "refs/rsi"]
            ),
            ""
        );

        git(remote.path(), &["update-ref", "-d", "refs/heads/develop"]);
        assert!(
            published_seat_base(repo.path(), Uuid::new_v4())
                .await
                .is_err()
        );
        assert_eq!(
            git(
                repo.path(),
                &["for-each-ref", "--format=%(refname)", "refs/rsi"]
            ),
            ""
        );
    }

    #[tokio::test]
    async fn a_checkout_without_the_published_tip_counts_its_lag_8637() {
        let (remote, repo, tip) = checkout_one_commit_behind();
        git(
            repo.path(),
            &["update-ref", "-d", "refs/remotes/origin/rolling"],
        );
        assert_eq!(behind_rolling(repo.path(), repo.path()).await, Some(1));
        git(repo.path(), &["merge", "-q", "--ff-only", &tip]);
        assert_eq!(behind_rolling(repo.path(), repo.path()).await, Some(0));
        advance_rolling_on_another_host(remote.path(), &tip);
        assert_eq!(behind_rolling(repo.path(), repo.path()).await, Some(1));
    }

    #[tokio::test]
    async fn a_failed_fetch_with_no_cached_rolling_still_reports_the_fallback_8637() {
        let (remote, repo, _tip) = checkout_one_commit_behind();
        let root = repo.path();
        git(root, &["update-ref", "-d", "refs/remotes/origin/rolling"]);
        drop(remote);
        let reason = published_seat_base(root, Uuid::new_v4()).await.unwrap_err();
        let head = git(root, &["rev-parse", "HEAD"]);

        let notice = seat_start_notice(None, Some(&reason), &head, root, root).await;

        for text in [
            reason.as_str(),
            head.as_str(),
            "seat_checkout_behind_rolling: unknown",
        ] {
            assert!(notice.contains(text), "{notice}");
        }
    }

    #[tokio::test]
    async fn the_fallback_notice_names_the_declared_integration_branch_9171() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(root.join(".rsi")).unwrap();
        std::fs::write(
            root.join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"develop\"\nmode = \"queue\"\n",
        )
        .unwrap();
        git(root, &["add", ".rsi/project.toml"]);
        git(root, &["commit", "-qm", "declare develop"]);
        let head = git(root, &["rev-parse", "HEAD"]);
        git(root, &["update-ref", "refs/remotes/origin/main", &head]);
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        let notice = seat_start_notice(None, Some("offline"), &head, root, root).await;
        assert!(
            notice.contains("merge origin/develop") && !notice.contains("merge origin/rolling"),
            "{notice}"
        );

        std::fs::write(root.join(".rsi/project.toml"), "version = 1\n").unwrap();
        git(root, &["commit", "-qam", "undeclare"]);
        let head = git(root, &["rev-parse", "HEAD"]);
        git(root, &["update-ref", "refs/remotes/origin/main", &head]);
        let notice = seat_start_notice(None, Some("offline"), &head, root, root).await;
        assert!(notice.contains("merge origin/rolling"), "{notice}");
    }

    #[tokio::test]
    async fn the_seat_notice_names_the_published_base_or_the_lag_8637() {
        let (_remote, repo, tip) = checkout_one_commit_behind();
        let root = repo.path();
        let handoff = git(root, &["rev-parse", "HEAD"]);
        let current = seat_start_notice(
            Some(&SeatHandoffSource::OnBranch(handoff.clone())),
            None,
            &tip,
            root,
            root,
        )
        .await;
        assert!(
            current.contains(&tip) && current.contains(&handoff),
            "{current}"
        );
        let plumbing = "d".repeat(40);
        let anchored = seat_start_notice(
            Some(&SeatHandoffSource::RefAnchored {
                handoff_commit: plumbing.clone(),
                branch_head: handoff.clone(),
            }),
            None,
            &tip,
            root,
            root,
        )
        .await;
        assert!(
            anchored.contains(&tip)
                && anchored.contains(&plumbing)
                && anchored.contains(&format!("git log {tip}..{handoff}"))
                && !anchored.contains(&format!("git log {tip}..{plumbing}")),
            "{anchored}"
        );
        let stale = seat_start_notice(None, Some("offline"), &handoff, root, root).await;
        assert!(stale.contains("seat_checkout_behind_rolling: 1"), "{stale}");
    }
}
