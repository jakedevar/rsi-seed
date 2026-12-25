//! Per-sandbox git state for the session list (#6615).
//!
//! The daemon observes each sandbox worktree with a few bounded git calls and
//! serves the result on the operator-only `GetSessionGitState` RPC; the TUI
//! renders [`SandboxGitStateV1::badge`] on the session row. The record answers
//! the one question a manager otherwise learns only from a handoff, or after
//! the work is lost: is anything in this sandbox at risk of being reclaimed?

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Tracking ref every sandbox is compared against.
pub const SANDBOX_GIT_STATE_TARGET: &str = "origin/rolling";

/// Upper bound on uncommitted paths counted (the count saturates here).
pub const SANDBOX_GIT_STATE_PATH_CAP: u32 = 999;

/// Git facts about one sandbox worktree at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxGitStateV1 {
    /// Commit the worktree HEAD points at (lowercase hex).
    pub head: String,
    /// Commits in HEAD that `origin/rolling` lacks.
    pub ahead: u32,
    /// Commits in `origin/rolling` that HEAD lacks.
    pub behind: u32,
    /// Changed or untracked paths in the worktree (saturates at
    /// [`SANDBOX_GIT_STATE_PATH_CAP`]).
    pub uncommitted_paths: u32,
    /// Commits in HEAD that the branch's remote-tracking ref lacks; zero when
    /// everything is pushed or already landed.
    pub unpushed_commits: u32,
    /// HEAD is an ancestor of `origin/rolling`.
    pub landed: bool,
}

impl SandboxGitStateV1 {
    /// Work exists here that no other ref preserves: uncommitted paths, or
    /// commits that are neither pushed nor landed.
    pub fn at_risk(&self) -> bool {
        self.uncommitted_paths > 0 || (!self.landed && self.unpushed_commits > 0)
    }

    /// Nothing to land, nothing uncommitted.
    pub fn is_quiet(&self) -> bool {
        self.landed && self.uncommitted_paths == 0
    }

    /// Compact row badge: `↑3` commits ahead of `origin/rolling`, `±2`
    /// uncommitted paths, `⇡1` unpushed commits, `✓` landed and clean. Empty
    /// only when the sandbox is a fresh checkout of the target (landed, clean
    /// and never ahead) — a landed sandbox also reads `✓`.
    pub fn badge(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ahead > 0 {
            parts.push(format!("\u{2191}{}", self.ahead));
        }
        if self.uncommitted_paths > 0 {
            let cap = SANDBOX_GIT_STATE_PATH_CAP;
            let plus = if self.uncommitted_paths >= cap {
                "+"
            } else {
                ""
            };
            parts.push(format!("\u{00B1}{}{plus}", self.uncommitted_paths));
        }
        if !self.landed && self.unpushed_commits > 0 {
            parts.push(format!("\u{21E1}{}", self.unpushed_commits));
        }
        if parts.is_empty() && self.is_quiet() {
            parts.push("\u{2713}".to_string());
        }
        parts.join(" ")
    }

    /// One-line explanation for an inspector or tooltip.
    pub fn detail(&self) -> String {
        format!(
            "{} ahead / {} behind {SANDBOX_GIT_STATE_TARGET}; {} uncommitted path(s); {} unpushed commit(s); {}",
            self.ahead,
            self.behind,
            self.uncommitted_paths,
            self.unpushed_commits,
            if self.landed { "landed" } else { "not landed" }
        )
    }
}

/// One session's observation: either the state or why none could be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitStateV1 {
    pub session_id: Uuid,
    pub observed_at: DateTime<Utc>,
    #[serde(default)]
    pub state: Option<SandboxGitStateV1>,
    /// Why `state` is absent (missing root, git failure, no tracking ref).
    #[serde(default)]
    pub unavailable: Option<String>,
}

/// Response of `GetSessionGitState`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitStatesV1 {
    pub sessions: Vec<SessionGitStateV1>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(ahead: u32, dirty: u32, unpushed: u32, landed: bool) -> SandboxGitStateV1 {
        SandboxGitStateV1 {
            head: "a".repeat(40),
            ahead,
            behind: 0,
            uncommitted_paths: dirty,
            unpushed_commits: unpushed,
            landed,
        }
    }

    #[test]
    fn badge_reports_ahead_dirty_and_unpushed() {
        let value = state(3, 2, 3, false);
        assert_eq!(value.badge(), "\u{2191}3 \u{00B1}2 \u{21E1}3");
        assert!(value.at_risk());
    }

    #[test]
    fn landed_clean_sandbox_reads_checkmark_and_is_not_at_risk() {
        let value = state(0, 0, 0, true);
        assert_eq!(value.badge(), "\u{2713}");
        assert!(!value.at_risk());
    }

    #[test]
    fn pushed_commits_ahead_are_not_at_risk() {
        let value = state(2, 0, 0, false);
        assert_eq!(value.badge(), "\u{2191}2");
        assert!(!value.at_risk());
    }

    #[test]
    fn uncommitted_paths_alone_are_at_risk_and_saturate() {
        let value = state(0, SANDBOX_GIT_STATE_PATH_CAP, 0, true);
        assert_eq!(value.badge(), "\u{00B1}999+");
        assert!(value.at_risk());
    }

    #[test]
    fn wire_form_round_trips() {
        let row = SessionGitStateV1 {
            session_id: Uuid::nil(),
            observed_at: Utc::now(),
            state: Some(state(1, 0, 1, false)),
            unavailable: None,
        };
        let json = serde_json::to_string(&row).unwrap();
        assert_eq!(
            serde_json::from_str::<SessionGitStateV1>(&json).unwrap(),
            row
        );
    }
}
