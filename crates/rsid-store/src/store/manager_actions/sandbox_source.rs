//! #1195: the sandbox source of a manager `create_session` (and so of
//! `AgentManagerLaunchIssueWorker`). Workers used to fork from the project
//! checkout's `HEAD`, which carries whatever the operator has checked out,
//! including unpublished commits. A create now records an explicit source on
//! its frozen fork source:
//!
//! - `rolling` (the default): resolved at launch to the freshly fetched
//!   `origin/rolling` tip, or origin's unambiguous default branch if rolling
//!   is absent (`RollingBasePolicy::PublishedTip`), recorded in the receipt
//!   and as the allocation's source commit (`base_commit` in progress);
//! - `commit`: that exact commit of the project repository;
//! - `path`: the committed `HEAD` of a registered worktree of the project
//!   repository, pinned here, at admission (and at prepare).
//!
//! Explicit-source refusals happen at admission. Published-source fetch and
//! discovery refusals happen at launch, before sandbox allocation.

use super::{ManagerActionClaimV2, ManagerActionSourceV2, ManagerFrozenSandboxSourceV1};
use crate::error::Result;
use crate::store::Store;
use crate::store::harness_manager_v2::refused;
use rsi_common::harness_manager_v2::{
    MANAGER_SANDBOX_SOURCE_COMMIT_UNKNOWN, MANAGER_SANDBOX_SOURCE_NOT_WORKTREE,
    ManagerSandboxSourceKindV1, ManagerSandboxSourceReceiptV1, ManagerSandboxSourceV1,
};
use rsi_common::types::Session;
use std::path::{Path, PathBuf};
use uuid::Uuid;

impl Store {
    /// Record the actual allocation source under the live execution claim.
    /// Admission cannot know a default source's SHA: it is fetched at launch.
    /// `published` is the resolved branch and, when that fetch failed and a
    /// proven-current cached tracking ref of the same branch was used instead,
    /// the proof (#6119).
    pub fn record_manager_sandbox_source(
        &self,
        claim: &ManagerActionClaimV2,
        commit: Option<&str>,
        published: Option<&(String, Option<String>)>,
    ) -> Result<String> {
        let Some(commit) = commit else {
            return Ok(String::new());
        };
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let op = self.manager_action_assert_claim(claim)?;
        let mut receipt = op.receipt;
        let mut notice = String::new();
        if let Some(source) = receipt.sandbox_source.as_mut() {
            notice = source.record_launch(commit, published);
            let changed = tx.execute(
                "UPDATE harness_manager_v2_operations SET outcome_json=?2 \
                 WHERE id=?1 AND state='running' AND row_version=?3 AND claim_boot_id=?4",
                rusqlite::params![
                    claim.id().to_string(),
                    serde_json::to_string(&receipt)?,
                    claim.operation.receipt.row_version,
                    claim.boot_id.to_string()
                ],
            )?;
            if changed != 1 {
                return Err(refused("manager_v2_claim_changed"));
            }
        }
        tx.commit()?;
        Ok(notice)
    }

    /// Containers carry hierarchy, not repository authority. In particular a
    /// portfolio seat can live in an entirely different project's checkout.
    pub(super) fn manager_action_project_repository(&self, project: Uuid) -> Result<PathBuf> {
        let path = self.get_project(project)?.and_then(|project| project.path);
        let attempted = path.as_deref().map_or_else(
            || "<unconfigured>".into(),
            |path| path.display().to_string(),
        );
        let unavailable = || {
            refused(&format!(
                "manager_sandbox_source_invalid: project {project} repository {attempted}: \
                 restore a usable registered Git worktree with a committed HEAD"
            ))
        };
        let path = path
            .filter(|path| path.is_absolute())
            .ok_or_else(unavailable)?;
        let root = std::fs::canonicalize(path).map_err(|_| unavailable())?;
        crate::sandbox::git_worktree::resolve_registered_worktree_head(&root, &root)
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        Ok(root)
    }

    /// Project the trusted registered repository without rewriting the
    /// container row. Leaf sources still require their original live custody.
    pub fn manager_action_project_source(&self, source: &Session) -> Result<Session> {
        let mut source = source.clone();
        if !rsi_common::is_leaf_kind(source.session_kind) {
            // Never turn a malformed or custody-bearing container into an
            // ordinary source by silently discarding its sandbox tuple.
            crate::sandbox::custody::CustodyService::authorize_ordinary(&source)?;
            let project = source
                .project_id
                .ok_or_else(|| refused("manager_v2_source_unavailable"))?;
            source.working_dir = self.manager_action_project_repository(project)?;
        }
        Ok(source)
    }

    /// Freeze the fork source of a `create_session` under `source` (its parent
    /// container) at the requested sandbox source. Unlike
    /// [`Self::manager_action_freeze_source`] the container checkout need not
    /// be clean: none of its uncommitted state is used.
    pub(super) fn manager_action_selected_source(
        &self,
        source: &Session,
        requested: Option<&ManagerSandboxSourceV1>,
    ) -> Result<ManagerActionSourceV2> {
        if let Some(requested) = requested {
            requested.validate().map_err(refused)?;
        }
        let root = self.manager_action_source_root(source)?;
        let (commit, selection) = match requested.unwrap_or(&ManagerSandboxSourceV1::Rolling {}) {
            ManagerSandboxSourceV1::Rolling {} => (
                crate::sandbox::git_worktree::observe_head_bounded(&root)?,
                ManagerFrozenSandboxSourceV1::Rolling,
            ),
            ManagerSandboxSourceV1::Commit(commit) => {
                crate::sandbox::git_worktree::require_commit_object_bounded(&root, commit)
                    .map_err(|_| refused(&format!(
                        "{MANAGER_SANDBOX_SOURCE_COMMIT_UNKNOWN}: git commit object {commit} unavailable in repository {}",
                        root.display()
                    )))?;
                (commit.clone(), ManagerFrozenSandboxSourceV1::Commit)
            }
            ManagerSandboxSourceV1::Path(path) => {
                let (commit, source_dirty) =
                    crate::sandbox::git_worktree::resolve_registered_worktree_head(
                        &root,
                        Path::new(path),
                    )
                    .map_err(|_| refused(&format!(
                        "{MANAGER_SANDBOX_SOURCE_NOT_WORKTREE}: cannot inspect source {path} in repository {}",
                        root.display()
                    )))?
                    .ok_or_else(|| refused(&format!(
                        "{MANAGER_SANDBOX_SOURCE_NOT_WORKTREE}: source {path} is not a registered worktree of repository {}",
                        root.display()
                    )))?;
                (
                    commit,
                    ManagerFrozenSandboxSourceV1::Path {
                        path: path.into(),
                        source_dirty,
                    },
                )
            }
        };
        Ok(ManagerActionSourceV2 {
            session_id: source.id,
            working_dir: source.working_dir.clone(),
            sandbox_root: source.sandbox_root.clone(),
            parent_working_dir: None,
            commit,
            custody_generation: self.manager_action_custody_generation(source.id)?,
            historical_commit: false,
            branch: None,
            sandbox_source: Some(selection),
            execution_pin: None,
        })
    }

    /// New creates use project repository authority while retaining the raw
    /// parent-directory snapshot. Lead handovers keep their existing source.
    pub(super) fn manager_action_selected_project_source(
        &self,
        source: &Session,
        requested: Option<&ManagerSandboxSourceV1>,
    ) -> Result<ManagerActionSourceV2> {
        let projected = self.manager_action_project_source(source)?;
        let mut frozen = self.manager_action_selected_source(&projected, requested)?;
        if !rsi_common::is_leaf_kind(source.session_kind) {
            frozen.parent_working_dir = Some(source.working_dir.clone());
        }
        Ok(frozen)
    }
}

/// The receipt projection of a frozen create source.
pub(super) fn sandbox_source_receipt(
    source: &ManagerActionSourceV2,
) -> Option<ManagerSandboxSourceReceiptV1> {
    let (kind, source_dirty) = match source.sandbox_source.as_ref()? {
        ManagerFrozenSandboxSourceV1::Rolling => (ManagerSandboxSourceKindV1::Rolling, false),
        ManagerFrozenSandboxSourceV1::Commit => (ManagerSandboxSourceKindV1::Commit, false),
        ManagerFrozenSandboxSourceV1::Path { source_dirty, .. } => {
            (ManagerSandboxSourceKindV1::Path, *source_dirty)
        }
    };
    let commit = (kind != ManagerSandboxSourceKindV1::Rolling).then(|| source.commit.clone());
    Some(ManagerSandboxSourceReceiptV1::admitted(
        kind,
        commit,
        source_dirty,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn source_receipt_keeps_default_pending_and_exact_sources_pinned_6023() {
        let commit = "0123456789abcdef0123456789abcdef01234567".to_string();
        let mut source = ManagerActionSourceV2 {
            session_id: Uuid::new_v4(),
            working_dir: PathBuf::from("project"),
            sandbox_root: None,
            parent_working_dir: None,
            commit: commit.clone(),
            custody_generation: None,
            historical_commit: false,
            branch: None,
            sandbox_source: Some(ManagerFrozenSandboxSourceV1::Rolling),
            execution_pin: None,
        };
        // Admission's local commit is only a fence, not the published SHA.
        let pending = sandbox_source_receipt(&source).unwrap();
        assert_eq!(pending.kind, ManagerSandboxSourceKindV1::Rolling);
        assert_eq!(pending.commit, None);
        for (selection, kind, dirty) in [
            (
                ManagerFrozenSandboxSourceV1::Commit,
                ManagerSandboxSourceKindV1::Commit,
                false,
            ),
            (
                ManagerFrozenSandboxSourceV1::Path {
                    path: PathBuf::from("worktree"),
                    source_dirty: true,
                },
                ManagerSandboxSourceKindV1::Path,
                true,
            ),
        ] {
            source.sandbox_source = Some(selection);
            let receipt = sandbox_source_receipt(&source).unwrap();
            assert_eq!(receipt.kind, kind);
            assert_eq!(receipt.commit.as_deref(), Some(commit.as_str()));
            assert_eq!(receipt.source_dirty, dirty);
        }
    }
}
