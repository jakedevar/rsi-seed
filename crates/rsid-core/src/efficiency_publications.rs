// #1018: the host-local reflog of origin/rolling is the publication record; no schema is involved.
use chrono::{DateTime, Utc};
use std::path::Path;
use std::process::Command;

pub const ROLLING_REF: &str = "refs/remotes/origin/rolling";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedStep {
    pub sha: String,
    pub committer_time: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publication {
    pub observed_at: DateTime<Utc>,
    pub new_tip: String,
    pub steps: Vec<PublishedStep>,
}

fn git_output(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(repo)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

// #1018: publications in `[from, to)`, oldest first; `None` means the count is unknown, not zero.
pub fn read_publications(
    repo: &Path,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Option<Vec<Publication>> {
    let reflog = git_output(
        repo,
        &[
            "reflog",
            "show",
            "--date=unix",
            "--format=%gd %H",
            ROLLING_REF,
        ],
    )?;
    // #1018: newest first, so the entry after a line is that line's old tip.
    let entries: Vec<(DateTime<Utc>, &str)> = reflog
        .lines()
        .filter_map(|line| {
            let (selector, sha) = line.split_once(' ')?;
            let seconds = selector.split_once("@{")?.1.strip_suffix('}')?;
            let observed = DateTime::from_timestamp(seconds.parse().ok()?, 0)?;
            Some((observed, sha))
        })
        .collect();
    let mut publications = Vec::new();
    for (index, (observed_at, new_tip)) in entries.iter().enumerate() {
        if *observed_at < from || *observed_at >= to {
            continue;
        }
        let Some((_, old_tip)) = entries.get(index + 1) else {
            continue;
        };
        if old_tip == new_tip {
            continue;
        }
        let range = format!("{old_tip}..{new_tip}");
        let log = git_output(
            repo,
            &["log", "--first-parent", "--format=%H %ct", range.as_str()],
        )?;
        let steps = log
            .lines()
            .filter_map(|line| {
                let (sha, seconds) = line.split_once(' ')?;
                Some(PublishedStep {
                    sha: sha.to_string(),
                    committer_time: DateTime::from_timestamp(seconds.parse().ok()?, 0)?,
                })
            })
            .collect();
        publications.push(Publication {
            observed_at: *observed_at,
            new_tip: (*new_tip).to_string(),
            steps,
        });
    }
    publications.reverse();
    Some(publications)
}

// #1018: nearest-rank percentile, `p` in `0.0..=1.0`.
pub fn percentile(samples: &[f64], p: f64) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|left, right| left.total_cmp(right));
    let rank = (p * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.saturating_sub(1)).copied()
}

#[cfg(test)]
mod tests {
    use super::percentile;

    #[test]
    fn percentile_uses_nearest_rank() {
        assert_eq!(percentile(&[], 0.5), None);
        let samples = [40.0, 10.0, 30.0, 20.0];
        assert_eq!(percentile(&samples, 0.5), Some(20.0));
        assert_eq!(percentile(&samples, 0.9), Some(40.0));
    }
}
