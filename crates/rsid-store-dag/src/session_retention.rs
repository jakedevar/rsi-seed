//! Bounded, logical archive sweep. The existing delegated archive predicate is
//! the common safety gate; this job adds delivery and operator-owned holds.

use crate::Store;
use crate::error::Result;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rsi_common::types::{SandboxCleanupState, Session};
use rsid_store::sandbox::git_worktree::pinned_sandbox::PinnedSandbox;
use rsid_store::store::manager_actions::RecoveryOwnerMode;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) const RETENTION_PAGE_SIZE: usize = 64;

#[rsid_store_ext::store_ext(SessionRetentionStore)]
impl Store {
    pub fn retention_candidates(&self, after: Option<&str>) -> Result<(Vec<Uuid>, Option<String>)> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM sessions WHERE status IN ('Completed','Failed','Interrupted')
             AND (?1 IS NULL OR id>?1) ORDER BY id LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![after, RETENTION_PAGE_SIZE as i64], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next = (rows.len() == RETENTION_PAGE_SIZE)
            .then(|| rows.last().cloned())
            .flatten();
        Ok((
            rows.into_iter()
                .filter_map(|id| Uuid::parse_str(&id).ok())
                .collect(),
            next,
        ))
    }

    /// Recheck under one IMMEDIATE transaction before changing a status. A
    /// false result is an exclusion; an error leaves the session untouched.
    ///
    /// Runs the git probes inline, so the caller holds the Store for the
    /// subprocesses: the periodic pass uses [`Self::retention_plan_one`], the
    /// probe outside the lock and [`Self::retention_finish_one`] instead.
    pub fn retention_archive_one(
        &self,
        id: Uuid,
        window_hours: i64,
    ) -> Result<Option<&'static str>> {
        let needs = match self.retention_plan_one(id, window_hours)? {
            RetentionPlan::Held(reason) => return Ok(Some(reason)),
            RetentionPlan::Probe(needs) => needs,
        };
        self.retention_finish_one(id, window_hours, &needs.probe())
    }

    /// Phase 1, read-only: evaluate every gate that needs no subprocess. A
    /// candidate a database gate holds is `Held`; one that passes them all
    /// returns the git facts the final gates will need (possibly none), which
    /// the caller gathers with [`RetentionGitNeeds::probe`] without the Store
    /// lock and hands to [`Self::retention_finish_one`].
    pub fn retention_plan_one(&self, id: Uuid, window_hours: i64) -> Result<RetentionPlan> {
        let needs = RefCell::new(RetentionGitNeeds::default());
        let verdict = self.retention_verdict(id, window_hours, &GitSource::Collect(&needs))?;
        Ok(match verdict {
            Some(reason) => RetentionPlan::Held(reason),
            None => RetentionPlan::Probe(needs.into_inner()),
        })
    }

    /// Phase 3: the full gate chain again under one IMMEDIATE transaction with
    /// the probed git facts, then the status change. A fact that no longer
    /// matches the row (the root moved, a fact is missing) holds the session as
    /// `probe_stale` for the next pass; an archive gate is never skipped.
    pub fn retention_finish_one(
        &self,
        id: Uuid,
        window_hours: i64,
        git: &RetentionGitFacts,
    ) -> Result<Option<&'static str>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if let Some(reason) = self.retention_verdict(id, window_hours, &GitSource::Probed(git))? {
            return Ok(Some(reason));
        }
        let now = Utc::now();
        let changed = self.conn.execute(
            "UPDATE sessions SET status='Archived',pending_archive=0,lead_session_id=NULL,
               retry_attempt=COALESCE(max_retries,retry_attempt),updated_at=?2
             WHERE id=?1 AND status IN ('Completed','Failed','Interrupted')",
            params![
                id.to_string(),
                now.to_rfc3339_opts(SecondsFormat::Nanos, true)
            ],
        )?;
        if changed != 1 {
            return Ok(Some("state_changed"));
        }
        Store::resolve_c5_autofile_pending_tx(&tx, id)?;
        Store::cancel_queued_recovery_for_archive_on(&tx, id)?;
        tx.commit()?;
        Ok(None)
    }

    /// The gate chain shared by both phases: `None` means every gate passed.
    fn retention_verdict(
        &self,
        id: Uuid,
        window_hours: i64,
        git: &GitSource<'_>,
    ) -> Result<Option<&'static str>> {
        let Some(session) = self.get_session(id)? else {
            return Ok(Some("missing"));
        };
        let now = Utc::now();
        if rsi_common::is_leaf_kind(session.session_kind) {
            return self.retention_leaf_blocker(&session, now, window_hours, git);
        }
        self.retention_container_blocker(&session, now, window_hours)
    }

    fn retention_common_blocker(
        &self,
        session: &Session,
        now: DateTime<Utc>,
        window_hours: i64,
    ) -> Result<Option<&'static str>> {
        if let Some(pause) = self.automatic_reclaim_pause_hold(session.id)? {
            return Ok(Some(pause));
        }
        match self.recovery_owner_gate(
            session.id,
            RecoveryOwnerMode::ManagerAction {
                allow_interrupted_resume: false,
                allow_soft_operator_pause: false,
            },
        ) {
            Ok(()) => {}
            Err(crate::error::DaemonError::InvalidParam(_)) => return Ok(Some("recovery_owner")),
            Err(error) => return Err(error),
        }
        if session.pinned_at.is_some() {
            return Ok(Some("pinned"));
        }
        if let Some(hold) = self.automatic_reclaim_resume_hold(session.id)? {
            return Ok(Some(hold));
        }
        let id = session.id.to_string();
        let wake: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scheduled_jobs WHERE enabled=1 AND
              (wake_session_id=?1 OR wake_mode=?2))",
            params![id, format!("on_terminal:{id}")],
            |r| r.get(0),
        )?;
        if wake {
            return Ok(Some("enabled_wake"));
        }
        let review: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_assignments WHERE
             state IN ('reserved','allocating','active') AND
             (author_session_id=?1 OR reviewer_session_id=?1))",
            [id],
            |r| r.get(0),
        )?;
        if review {
            return Ok(Some("live_review"));
        }
        let recent = self
            .delegated_last_activity(session)?
            .is_none_or(|at| at > now - Duration::hours(window_hours));
        if recent {
            return Ok(Some("recent_activity"));
        }
        Ok(None)
    }

    fn retention_leaf_blocker(
        &self,
        session: &Session,
        now: DateTime<Utc>,
        window_hours: i64,
        git: &GitSource<'_>,
    ) -> Result<Option<&'static str>> {
        if self
            .delegated_archive_blocker_with_window(session, now, window_hours)?
            .is_some()
        {
            return Ok(Some("archive_gate"));
        }
        if let Some(blocker) = self.retention_common_blocker(session, now, window_hours)? {
            return Ok(Some(blocker));
        }
        if let Some(project) = session.project_id
            && self.manager_v2_session_is_sealed_source(project, session.id)?
        {
            return Ok(Some("sealed_source"));
        }
        let root = session.sandbox_root.as_deref();
        let hub = match root {
            Some(_) => self.retention_custody_hub(session.id)?,
            None => None,
        };
        let target = ProbeTarget {
            root,
            hub: hub.as_deref(),
        };
        if session.sandbox_cleanup_state == Some(SandboxCleanupState::Live) {
            match git.worktree_clean(target) {
                None => return Ok(Some("probe_stale")),
                Some(false) => return Ok(Some("live_worktree")),
                Some(true) => {}
            }
        }
        let filed: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE created_by_session_id=?1)",
            [session.id.to_string()],
            |r| r.get(0),
        )?;
        if filed {
            return Ok(None);
        }
        match git.delivered(target) {
            None => Ok(Some("probe_stale")),
            Some(None) => Ok(Some("delivery_unknown")),
            Some(Some(false)) => Ok(Some("undelivered")),
            Some(Some(true)) => Ok(None),
        }
    }

    // #7793: a probe trusts only the canonical repository of the session's own verified, live custody root.
    fn retention_custody_hub(&self, id: Uuid) -> Result<Option<PathBuf>> {
        Ok(self
            .conn
            .query_row(
                "SELECT r.canonical_repo_dir FROM sessions s
                   JOIN sandbox_custody_roots r ON r.custody_id=s.sandbox_custody_id
                  WHERE s.id=?1 AND r.state='live' AND r.validation_state='verified'
                    AND r.owner_session_id=s.id AND r.sandbox_root=s.sandbox_root",
                [id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(PathBuf::from))
    }

    fn retention_container_blocker(
        &self,
        session: &Session,
        now: DateTime<Utc>,
        window_hours: i64,
    ) -> Result<Option<&'static str>> {
        if self
            .retention_common_blocker(session, now, window_hours)?
            .is_some()
        {
            return Ok(Some("container_hold"));
        }
        for id in self
            .manager_action_descendant_ids(session.id)?
            .into_iter()
            .skip(1)
        {
            let descendant = self.get_session(id)?;
            if descendant.is_some_and(|row| {
                !matches!(
                    row.status,
                    rsi_common::types::SessionStatus::Archived
                        | rsi_common::types::SessionStatus::Deleted
                )
            }) {
                return Ok(Some("children_live"));
            }
        }
        Ok(None)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionGitNeeds {
    root: Option<PathBuf>,
    hub: Option<PathBuf>,
    live_worktree: bool,
    delivery: bool,
}

impl RetentionGitNeeds {
    pub fn is_empty(&self) -> bool {
        !self.live_worktree && !self.delivery
    }

    pub fn probe(&self) -> RetentionGitFacts {
        let sandbox = (self.live_worktree || self.delivery)
            .then(|| self.pinned_sandbox())
            .flatten();
        let clean_of = || {
            sandbox
                .as_ref()
                .zip(self.hub.as_deref())
                .is_some_and(|(sandbox, hub)| sandbox_clean(hub, sandbox))
        };
        let clean = self.live_worktree.then(clean_of);
        let delivered = self.delivery.then(|| {
            if !clean.unwrap_or_else(clean_of) {
                return Some(false);
            }
            let (sandbox, hub) = sandbox.as_ref().zip(self.hub.as_deref())?;
            sandbox_delivered(hub, sandbox)
        });
        RetentionGitFacts {
            root: self.root.clone(),
            hub: self.hub.clone(),
            worktree_clean: clean,
            delivered,
        }
    }

    fn pinned_sandbox(&self) -> Option<PinnedSandbox> {
        let (root, hub) = self.root.as_deref().zip(self.hub.as_deref())?;
        PinnedSandbox::prove(hub, root)
            .inspect_err(|error| warn_once(root, "bind the sandbox to its custody hub", error))
            .ok()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionGitFacts {
    root: Option<PathBuf>,
    hub: Option<PathBuf>,
    worktree_clean: Option<bool>,
    delivered: Option<Option<bool>>,
}

impl RetentionGitFacts {
    fn describes(&self, target: ProbeTarget<'_>) -> bool {
        self.root.as_deref() == target.root && self.hub.as_deref() == target.hub
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionPlan {
    Held(&'static str),
    Probe(RetentionGitNeeds),
}

#[derive(Clone, Copy)]
pub(crate) struct ProbeTarget<'a> {
    root: Option<&'a Path>,
    hub: Option<&'a Path>,
}

pub(crate) enum GitSource<'a> {
    Collect(&'a RefCell<RetentionGitNeeds>),
    Probed(&'a RetentionGitFacts),
}

impl GitSource<'_> {
    fn worktree_clean(&self, target: ProbeTarget<'_>) -> Option<bool> {
        let Some(root) = target.root else {
            return Some(false);
        };
        match self {
            Self::Collect(needs) => {
                let mut needs = needs.borrow_mut();
                needs.root = Some(root.to_path_buf());
                needs.hub = target.hub.map(Path::to_path_buf);
                needs.live_worktree = true;
                Some(true)
            }
            Self::Probed(facts) if facts.describes(target) => facts.worktree_clean,
            Self::Probed(_) => None,
        }
    }

    fn delivered(&self, target: ProbeTarget<'_>) -> Option<Option<bool>> {
        let Some(root) = target.root else {
            return Some(Some(false));
        };
        match self {
            Self::Collect(needs) => {
                let mut needs = needs.borrow_mut();
                needs.root = Some(root.to_path_buf());
                needs.hub = target.hub.map(Path::to_path_buf);
                needs.delivery = true;
                Some(Some(true))
            }
            Self::Probed(facts) if facts.describes(target) => facts.delivered,
            Self::Probed(_) => None,
        }
    }
}

fn warn_once(subject: &Path, action: &str, error: &crate::error::DaemonError) {
    use std::collections::HashSet;
    use std::sync::{LazyLock, Mutex};
    static REPORTED: LazyLock<Mutex<HashSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    if REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(subject.to_path_buf())
    {
        tracing::warn!(subject = %subject.display(), caller = "session_retention", action, %error, "retention git probe failed; holding retention");
    }
}

fn sandbox_clean(hub: &Path, sandbox: &PinnedSandbox) -> bool {
    sandbox
        .clean_and_idle(hub)
        .inspect_err(|error| warn_once(sandbox.root(), "observe the pinned worktree", error))
        .unwrap_or(false)
}

fn sandbox_delivered(hub: &Path, sandbox: &PinnedSandbox) -> Option<bool> {
    rsid_store::sandbox::git_worktree::pinned_sandbox::head_delivered_to_hub_rolling(hub, sandbox)
        .inspect_err(|error| warn_once(hub, "judge delivery against the hub's rolling", error))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::{
        ConversationEvent, EventType, NewIssue, Project, Role, SessionKind, SessionStatus,
    };
    use rsid_core::sandbox_git::SandboxLayout;
    use rsid_store::test_support::CustodySandbox;
    use std::process::Command;

    fn fixture() -> (Store, Uuid) {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: Uuid::new_v4(),
            name: "retention".into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.insert_project(&project).unwrap();
        (store, project.id)
    }

    fn old_leaf(store: &Store, project: Uuid) -> Uuid {
        let mut session = rsid_store::test_support::make_test_session();
        session.project_id = Some(project);
        session.status = SessionStatus::Completed;
        session.updated_at = Utc::now() - Duration::hours(50);
        session.created_at = session.updated_at;
        store.insert_session(&session).unwrap();
        session.id
    }

    fn file_issue(store: &Store, project: Uuid, session: Uuid) {
        store
            .create_issue(&NewIssue {
                project_id: project,
                title: "Follow-up".into(),
                body: String::new(),
                priority: None,
                labels: vec![],
                created_by_session_id: Some(session),
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap();
    }

    #[test]
    fn filed_idle_leaf_archives_logically_and_holds_are_preserved() {
        let (store, project) = fixture();
        let undelivered = old_leaf(&store, project);
        assert_eq!(
            store.retention_archive_one(undelivered, 24).unwrap(),
            Some("undelivered")
        );
        assert_eq!(
            store.get_session(undelivered).unwrap().unwrap().status,
            SessionStatus::Completed
        );

        let filed = old_leaf(&store, project);
        file_issue(&store, project, filed);
        assert_eq!(store.retention_archive_one(filed, 24).unwrap(), None);
        assert_eq!(
            store.get_session(filed).unwrap().unwrap().status,
            SessionStatus::Archived
        );

        let pinned = old_leaf(&store, project);
        file_issue(&store, project, pinned);
        store.toggle_session_pin(pinned).unwrap();
        assert!(store.retention_archive_one(pinned, 24).unwrap().is_some());
        assert_eq!(
            store.get_session(pinned).unwrap().unwrap().status,
            SessionStatus::Completed
        );

        let paused = old_leaf(&store, project);
        file_issue(&store, project, paused);
        store.record_manager_operator_pause(paused, true).unwrap();
        assert!(store.retention_archive_one(paused, 24).unwrap().is_some());
        assert_eq!(
            store.get_session(paused).unwrap().unwrap().status,
            SessionStatus::Completed
        );

        let recent = old_leaf(&store, project);
        file_issue(&store, project, recent);
        assert!(store.retention_archive_one(recent, 72).unwrap().is_some());
        assert_eq!(
            store.get_session(recent).unwrap().unwrap().status,
            SessionStatus::Completed
        );
    }

    /// An Epic with a manager appointed over it, and a finished, filed leaf
    /// under the Epic: only the project policy can hold the leaf.
    fn leaf_under_managed_epic(store: &Store, project: Uuid) -> (Uuid, Uuid, Uuid) {
        use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
        let mut manager = rsid_store::test_support::make_test_session();
        manager.project_id = Some(project);
        manager.session_kind = SessionKind::Standard;
        manager.status = SessionStatus::Completed;
        store.insert_session(&manager).unwrap();
        let mut group = manager.clone();
        group.id = Uuid::new_v4();
        group.session_kind = SessionKind::Group;
        store.insert_session(&group).unwrap();
        let mut epic = manager.clone();
        epic.id = Uuid::new_v4();
        epic.session_kind = SessionKind::Epic;
        epic.status = SessionStatus::Running;
        epic.parent_id = Some(group.id);
        store.insert_session(&epic).unwrap();
        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                group_ids: Vec::new(),
                project_id: project,
                session_id: manager.id,
                epic_ids: Some(vec![epic.id]),
                expected_row_version: 0,
            })
            .unwrap();
        let leaf = old_leaf(store, project);
        store
            .conn
            .execute(
                "UPDATE sessions SET parent_id=?2 WHERE id=?1",
                params![leaf.to_string(), epic.id.to_string()],
            )
            .unwrap();
        file_issue(store, project, leaf);
        (manager.id, epic.id, leaf)
    }

    fn set_policy(
        store: &Store,
        project: Uuid,
        version: i64,
        paused: bool,
        paused_epic_ids: Vec<Uuid>,
    ) {
        use rsi_common::harness_manager_v2::{
            ConfigureHarnessManagerPolicyRequestV2, ManagerCapabilityV2, ManagerPolicyV2,
        };
        store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: project,
                expected_scope_version: 1,
                expected_policy_version: version,
                idempotency_key: format!("policy-{version}"),
                policy: ManagerPolicyV2 {
                    capabilities: vec![ManagerCapabilityV2::WorkPlan],
                    paused,
                    paused_epic_ids,
                    ..Default::default()
                },
            })
            .unwrap();
    }

    /// #2683: a leaf covered only by its Epic's (or the project's) policy pause
    /// has no per-worker operator marker and no unfinished Issue, yet the shared
    /// automatic-reclaim predicate (which the settlement audit and its
    /// pre-effect fence consult) must hold it, exactly as the archive does; an
    /// explicit archive does not consult it, and lifting the pause releases it.
    #[test]
    fn an_epic_or_project_policy_pause_holds_the_shared_automatic_reclaim_predicate() {
        let (store, project) = fixture();
        let (_manager, epic, leaf) = leaf_under_managed_epic(&store, project);
        set_policy(&store, project, 0, false, Vec::new());
        assert_eq!(store.automatic_reclaim_resume_hold(leaf).unwrap(), None);

        set_policy(&store, project, 1, false, vec![epic]);
        assert_eq!(
            store.automatic_reclaim_resume_hold(leaf).unwrap(),
            Some("manager_policy_paused"),
            "the Epic pause alone holds the worker"
        );
        assert_eq!(
            store.retention_archive_one(leaf, 24).unwrap(),
            Some("manager_policy_paused")
        );
        // A session outside the paused Epic is not held by it.
        let outside = old_leaf(&store, project);
        assert_eq!(store.automatic_reclaim_resume_hold(outside).unwrap(), None);

        set_policy(&store, project, 2, true, Vec::new());
        assert_eq!(
            store.automatic_reclaim_resume_hold(outside).unwrap(),
            Some("manager_policy_paused"),
            "the project-wide pause holds every worker of the project"
        );

        set_policy(&store, project, 3, false, Vec::new());
        assert_eq!(store.automatic_reclaim_resume_hold(leaf).unwrap(), None);
        assert_eq!(store.retention_archive_one(leaf, 24).unwrap(), None);
    }

    #[test]
    fn terminal_container_waits_for_children_then_cascades() {
        let (store, project) = fixture();
        let mut container = rsid_store::test_support::make_test_session();
        container.project_id = Some(project);
        container.session_kind = SessionKind::Group;
        container.status = SessionStatus::Completed;
        container.updated_at = Utc::now() - Duration::hours(50);
        container.created_at = container.updated_at;
        store.insert_session(&container).unwrap();
        let mut child = rsid_store::test_support::make_test_session();
        child.project_id = Some(project);
        child.parent_id = Some(container.id);
        child.status = SessionStatus::Completed;
        child.updated_at = container.updated_at;
        child.created_at = container.created_at;
        store.insert_session(&child).unwrap();
        file_issue(&store, project, child.id);
        assert!(
            store
                .retention_archive_one(container.id, 24)
                .unwrap()
                .is_some()
        );
        assert_eq!(store.retention_archive_one(child.id, 24).unwrap(), None);
        assert_eq!(store.retention_archive_one(container.id, 24).unwrap(), None);
    }

    #[test]
    fn candidate_page_is_bounded_and_advances() {
        let (store, project) = fixture();
        for _ in 0..(RETENTION_PAGE_SIZE + 1) {
            old_leaf(&store, project);
        }
        let (first, cursor) = store.retention_candidates(None).unwrap();
        assert_eq!(first.len(), RETENTION_PAGE_SIZE);
        let (second, end) = store.retention_candidates(cursor.as_deref()).unwrap();
        assert_eq!(second.len(), 1);
        assert!(end.is_none());
        assert!(!first.contains(&second[0]));
    }

    #[test]
    fn resume_wake_human_gate_and_untracked_worktree_hold_filed_leaf() {
        let (store, project) = fixture();
        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let waking = old_leaf(&store, project);
        file_issue(&store, project, waking);
        store.conn.execute(
            "INSERT INTO scheduled_jobs(id,name,message,schedule_json,next_fire_at,enabled,created_at,updated_at,wake_mode,wake_session_id)
             VALUES(?1,'resume','continue','{}',?2,1,?2,?2,'resume',?3)",
            params![Uuid::new_v4().to_string(), stamp, waking.to_string()],
        ).unwrap();
        assert!(store.retention_archive_one(waking, 24).unwrap().is_some());

        let gated = old_leaf(&store, project);
        file_issue(&store, project, gated);
        store
            .conn
            .execute(
                "UPDATE sessions SET pending_archive=1 WHERE id=?1",
                [gated.to_string()],
            )
            .unwrap();
        assert!(store.retention_archive_one(gated, 24).unwrap().is_some());

        let dirty = old_leaf(&store, project);
        file_issue(&store, project, dirty);
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(dir.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=Retention Test",
                    "-c",
                    "user.email=retention@example.invalid",
                    "commit",
                    "--quiet",
                    "--allow-empty",
                    "-m",
                    "base"
                ])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(dir.path().join("untracked.txt"), "pending").unwrap();
        store.conn.execute(
            "UPDATE sessions SET sandbox_kind='GitWorktree',sandbox_root=?2,sandbox_cleanup_state='Live' WHERE id=?1",
            params![dirty.to_string(), dir.path().to_str().unwrap()],
        ).unwrap();
        assert_eq!(
            store.retention_archive_one(dirty, 24).unwrap(),
            Some("live_worktree")
        );
        for id in [waking, gated, dirty] {
            assert_eq!(
                store.get_session(id).unwrap().unwrap().status,
                SessionStatus::Completed
            );
        }
    }

    #[test]
    fn missing_rolling_ref_is_unknown_without_process_stderr() {
        const CHILD: &str = "SEED_RETENTION_MISSING_REF_TEST_CHILD";
        if rsi_common::identity::env_var_os(CHILD).is_some() {
            let (mut store, project) = fixture();
            let (leaf, sandbox) = sandboxed_leaf(&mut store, project, SandboxLayout::Linked);
            sandbox.drop_hub_rolling();
            let RetentionPlan::Probe(needs) = store.retention_plan_one(leaf, 24).unwrap() else {
                panic!("expected a probe plan");
            };
            assert_eq!(needs.probe().delivered, Some(None));
            return;
        }
        let module = module_path!().split_once("::").map_or("", |(_, rest)| rest);
        let filter = format!("{module}::missing_rolling_ref_is_unknown_without_process_stderr");
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", filter.as_str(), "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn clean_worktree_head_archives_only_after_the_hub_rolling_contains_it() {
        for layout in [SandboxLayout::Linked, SandboxLayout::Private] {
            let (mut store, project) = fixture();
            let (source, sandbox) = sandboxed_leaf(&mut store, project, layout);
            sandbox.commit_in_root();
            assert_eq!(
                store.retention_archive_one(source, 24).unwrap(),
                Some("undelivered"),
                "{layout:?}"
            );
            sandbox.deliver();
            assert_eq!(
                store.retention_archive_one(source, 24).unwrap(),
                None,
                "{layout:?}"
            );
            assert_eq!(
                store.get_session(source).unwrap().unwrap().status,
                SessionStatus::Archived
            );
        }
    }

    #[test]
    fn a_clean_private_clone_claiming_delivery_the_hub_denies_is_held_7793() {
        let (mut store, project) = fixture();
        let (source, sandbox) = sandboxed_leaf(&mut store, project, SandboxLayout::Private);
        sandbox.commit_in_root();
        sandbox.git(
            &sandbox.root,
            &["update-ref", "refs/remotes/origin/rolling", "HEAD"],
        );
        assert_eq!(
            store.retention_archive_one(source, 24).unwrap(),
            Some("undelivered")
        );
        assert_eq!(
            store.get_session(source).unwrap().unwrap().status,
            SessionStatus::Completed
        );
    }

    #[test]
    fn forged_hubs_ambiguous_layouts_and_unbound_roots_are_held_7793() {
        let (mut store, project) = fixture();

        let (forged, sandbox) = sandboxed_leaf(&mut store, project, SandboxLayout::Private);
        let head = sandbox.commit_in_root();
        let fake = sandbox.forge_private_hub(&head);
        assert_eq!(
            rsid_core::sandbox_git::private_sandbox_hub_objects(&sandbox.root.join(".git")),
            Some(std::fs::canonicalize(fake.join(".git/objects")).unwrap()),
            "the forged hub passes the structural proof"
        );
        assert_eq!(
            store.retention_archive_one(forged, 24).unwrap(),
            Some("live_worktree")
        );

        let (symlinked, sandbox) = sandboxed_leaf(&mut store, project, SandboxLayout::Private);
        sandbox.deliver();
        let moved = sandbox.temp.path().join("moved-git");
        std::fs::rename(sandbox.root.join(".git"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, sandbox.root.join(".git")).unwrap();
        assert_eq!(
            store.retention_archive_one(symlinked, 24).unwrap(),
            Some("live_worktree")
        );

        let unbound = old_leaf(&store, project);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        sandbox.git(&root, &["init", "-q"]);
        sandbox.git(&root, &["commit", "-q", "--allow-empty", "-m", "work"]);
        sandbox.git(
            &root,
            &["update-ref", "refs/remotes/origin/rolling", "HEAD"],
        );
        store.conn.execute(
            "UPDATE sessions SET sandbox_kind='GitWorktree',sandbox_root=?2,sandbox_cleanup_state='Live' WHERE id=?1",
            params![unbound.to_string(), root.to_str().unwrap()],
        ).unwrap();
        assert_eq!(
            store.retention_archive_one(unbound, 24).unwrap(),
            Some("live_worktree")
        );
        for id in [forged, symlinked, unbound] {
            assert_eq!(
                store.get_session(id).unwrap().unwrap().status,
                SessionStatus::Completed
            );
        }
    }

    #[test]
    fn a_hung_git_probe_holds_retention_7793() {
        let (mut store, project) = fixture();
        let (leaf, sandbox) = sandboxed_leaf(&mut store, project, SandboxLayout::Private);
        let index = sandbox.root.join(".git/index");
        let RetentionPlan::Probe(needs) = store.retention_plan_one(leaf, 24).unwrap() else {
            panic!("expected a probe plan");
        };
        std::fs::remove_file(&index).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(&index)
                .status()
                .unwrap()
                .success()
        );
        let started = std::time::Instant::now();
        let facts =
            rsid_store::sandbox::git_worktree::pinned_sandbox::with_pinned_git_timeout_for_test(
                std::time::Duration::from_secs(2),
                || needs.probe(),
            );
        assert!(started.elapsed() < std::time::Duration::from_secs(25));
        assert_eq!(facts.worktree_clean, Some(false));
        std::fs::remove_file(&index).unwrap();
        sandbox.git(&sandbox.root, &["read-tree", "HEAD"]);
        assert_eq!(
            store.retention_finish_one(leaf, 24, &facts).unwrap(),
            Some("live_worktree")
        );
        assert_eq!(
            store.get_session(leaf).unwrap().unwrap().status,
            SessionStatus::Completed
        );
    }

    #[test]
    fn a_filed_leaf_whose_head_cannot_be_resolved_is_held_7793() {
        for layout in [SandboxLayout::Private, SandboxLayout::Linked] {
            let (mut store, project) = fixture();
            let (leaf, sandbox) = sandboxed_leaf(&mut store, project, layout);
            file_issue(&store, project, leaf);
            sandbox.git(&sandbox.root, &["rm", "-q", "tracked"]);
            sandbox.git(
                &sandbox.root,
                &["symbolic-ref", "HEAD", "refs/heads/unborn-7793"],
            );
            assert_eq!(
                sandbox.git(
                    &sandbox.root,
                    &["status", "--porcelain", "--untracked-files=all"]
                ),
                "",
                "{layout:?}: the tree reads clean while HEAD names no commit"
            );
            assert_eq!(
                store.retention_archive_one(leaf, 24).unwrap(),
                Some("live_worktree"),
                "{layout:?}"
            );
            assert_eq!(
                store.get_session(leaf).unwrap().unwrap().status,
                SessionStatus::Completed
            );
        }
    }

    /// #247: a manager-halted worker whose Issue is still `InProgress` with no
    /// final report in its latest turn is paused work, whatever Issue handoffs
    /// it published. Its clean, delivered tree does not let the automatic
    /// archive retire it (that would purge the root the manager plans to
    /// resume); a current final report or a closed Issue releases it.
    #[test]
    fn an_unfinished_issue_worker_is_not_archived_until_it_reports_or_its_issue_ends() {
        let (store, project) = fixture();
        let manager = old_leaf(&store, project);
        let issue_for = |status: &str| {
            let issue = store
                .create_issue(&NewIssue {
                    project_id: project,
                    title: "bound Issue".into(),
                    body: String::new(),
                    priority: None,
                    labels: vec![],
                    created_by_session_id: None,
                    assignee: None,
                    idea_id: None,
                    source_event_id: None,
                    source_finding_ref: None,
                })
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE issues SET status=?2 WHERE id=?1",
                    params![issue.id.to_string(), status],
                )
                .unwrap();
            issue.id
        };
        let halted_worker = |issue: Uuid| {
            let worker = old_leaf(&store, project);
            file_issue(&store, project, worker);
            store
                .update_session_status(worker, SessionStatus::Interrupted)
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE sessions SET updated_at=?2 WHERE id=?1",
                    params![
                        worker.to_string(),
                        (Utc::now() - Duration::hours(50))
                            .to_rfc3339_opts(SecondsFormat::Nanos, true)
                    ],
                )
                .unwrap();
            let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            let payload = serde_json::json!({
                "request": {"operation": {"action": "create_session"}},
                "issue_binding": {"issue_id": issue.to_string()},
            });
            store
                .conn
                .execute(
                    "INSERT INTO harness_manager_v2_operations(id,project_id,manager_session_id,
                        scope_version,policy_version,idempotency_key,fingerprint,kind,payload_json,
                        state,target_session_id,outcome_json,not_before,created_at,updated_at)
                     VALUES(?1,?2,?3,1,1,?1,'fixture','lifecycle_action',?4,'succeeded',?5,'{}',?6,?6,?6)",
                    params![
                        Uuid::new_v4().to_string(),
                        project.to_string(),
                        manager.to_string(),
                        payload.to_string(),
                        worker.to_string(),
                        stamp
                    ],
                )
                .unwrap();
            worker
        };

        let issue = issue_for("InProgress");
        let paused = halted_worker(issue);
        assert_eq!(
            store.retention_archive_one(paused, 24).unwrap(),
            Some("unfinished_issue_worker")
        );
        assert_eq!(
            store.get_session(paused).unwrap().unwrap().status,
            SessionStatus::Interrupted
        );
        let held = store.retention_input_fingerprint(paused, 24).unwrap();
        assert_eq!(held, store.retention_input_fingerprint(paused, 24).unwrap());
        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "UPDATE issues SET updated_at=?2 WHERE id=?1",
                params![issue.to_string(), stamp],
            )
            .unwrap();
        let updated = store.retention_input_fingerprint(paused, 24).unwrap();
        assert_ne!(held, updated);
        store
            .conn
            .execute(
                "UPDATE issues SET archived_at=?2 WHERE id=?1",
                params![issue.to_string(), stamp],
            )
            .unwrap();
        let archived = store.retention_input_fingerprint(paused, 24).unwrap();
        assert_ne!(updated, archived);
        store
            .conn
            .execute(
                "UPDATE issues SET archived_at=NULL WHERE id=?1",
                [issue.to_string()],
            )
            .unwrap();
        assert_eq!(
            updated,
            store.retention_input_fingerprint(paused, 24).unwrap()
        );
        store
            .conn
            .execute(
                "UPDATE issues SET status='Closed' WHERE id=?1",
                [issue.to_string()],
            )
            .unwrap();
        assert_ne!(
            updated,
            store.retention_input_fingerprint(paused, 24).unwrap()
        );
        assert_eq!(store.retention_archive_one(paused, 24).unwrap(), None);
        assert_eq!(
            store.get_session(paused).unwrap().unwrap().status,
            SessionStatus::Archived
        );

        // A final assistant report in the latest turn (the existing report
        // contract) finishes the worker; the Issue stays InProgress.
        let issue = issue_for("InProgress");
        let finished = halted_worker(issue);
        let event = |worker: Uuid, sequence: i32, role: Role, content: &str, hours: i64| {
            store
                .insert_event(&ConversationEvent {
                    id: 0,
                    session_id: worker,
                    sequence,
                    event_type: EventType::Message,
                    role: Some(role),
                    content: content.into(),
                    tool_name: None,
                    tool_input: None,
                    created_at: Utc::now() - Duration::hours(hours),
                    offload_id: None,
                    tool_use_id: None,
                    metadata: None,
                })
                .unwrap();
        };
        assert_eq!(
            store.retention_archive_one(finished, 24).unwrap(),
            Some("unfinished_issue_worker")
        );
        event(
            finished,
            1,
            Role::Assistant,
            "PIPELINE HANDOFF — IMPLEMENTATION:\nRESULT: done",
            48,
        );
        assert_eq!(store.retention_archive_one(finished, 24).unwrap(), None);
        assert_eq!(
            store.get_session(finished).unwrap().unwrap().status,
            SessionStatus::Archived
        );

        // An OLD (pre-verification) handoff, then the manager's Continue, then
        // a halt: the Issue is unfinished again, so the worker stays held.
        let issue = issue_for("InProgress");
        let continued = halted_worker(issue);
        let at = |hours: i64| {
            (Utc::now() - Duration::hours(hours)).to_rfc3339_opts(SecondsFormat::Nanos, true)
        };
        store
            .conn
            .execute(
                "INSERT INTO issue_handoffs
                     (issue_id, sequence, project_id, author_session_id, idempotency_key,
                      body, created_at)
                 VALUES (?1, 1, ?2, ?3, 'handoff-247', 'PREVERIFICATION', ?4)",
                params![
                    issue.to_string(),
                    project.to_string(),
                    continued.to_string(),
                    at(49)
                ],
            )
            .unwrap();
        event(
            continued,
            1,
            Role::User,
            "Continue: correct the review finding",
            48,
        );
        // A handoff published in the current turn without a final assistant
        // report is progress, not completion.
        store
            .conn
            .execute(
                "INSERT INTO issue_handoffs
                     (issue_id, sequence, project_id, author_session_id, idempotency_key,
                      body, created_at)
                 VALUES (?1, 2, ?2, ?3, 'handoff-247-2', 'WIP', ?4)",
                params![
                    issue.to_string(),
                    project.to_string(),
                    continued.to_string(),
                    at(47)
                ],
            )
            .unwrap();
        assert_eq!(
            store.retention_archive_one(continued, 24).unwrap(),
            Some("unfinished_issue_worker")
        );
        assert_eq!(
            store.get_session(continued).unwrap().unwrap().status,
            SessionStatus::Interrupted
        );
    }

    /// #1098: a Completed worker with commits not on rolling and an armed
    /// manager watch stays continuable across a cleanup pass, even when it
    /// filed an Issue (which otherwise exempts the delivery check).
    #[test]
    fn unlanded_worker_with_armed_manager_watch_stays_continuable() {
        let (store, project) = fixture();
        let manager = old_leaf(&store, project);
        let worker = old_leaf(&store, project);
        file_issue(&store, project, worker);
        store
            .conn
            .execute(
                "UPDATE sessions SET parent_id=?2 WHERE id=?1",
                params![worker.to_string(), manager.to_string()],
            )
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args([
                    "-c",
                    "user.name=Retention Test",
                    "-c",
                    "user.email=r@example.invalid",
                ])
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        };
        assert!(git(&["init", "--quiet"]));
        assert!(git(&["commit", "--quiet", "--allow-empty", "-m", "base"]));
        assert!(git(&["update-ref", "refs/remotes/origin/rolling", "HEAD"]));
        assert!(git(&[
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "unlanded work"
        ]));
        store.conn.execute(
            "UPDATE sessions SET sandbox_kind='GitWorktree',sandbox_root=?2,sandbox_cleanup_state='Live' WHERE id=?1",
            params![worker.to_string(), dir.path().to_str().unwrap()],
        ).unwrap();
        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let watch = Uuid::new_v4();
        store.conn.execute(
            "INSERT INTO scheduled_jobs(id,name,message,schedule_json,next_fire_at,enabled,created_at,updated_at,wake_mode,wake_session_id)
             VALUES(?1,'watch','report','{}',?2,1,?2,?2,?3,?4)",
            params![watch.to_string(), stamp, format!("on_terminal:{worker}"), manager.to_string()],
        ).unwrap();
        assert!(store.retention_archive_one(worker, 24).unwrap().is_some());
        assert_eq!(
            store.get_session(worker).unwrap().unwrap().status,
            SessionStatus::Completed
        );
    }

    fn sandboxed_leaf(
        store: &mut Store,
        project: Uuid,
        layout: SandboxLayout,
    ) -> (Uuid, CustodySandbox) {
        let mut session = rsid_store::test_support::make_test_session();
        session.project_id = Some(project);
        session.status = SessionStatus::Completed;
        session.updated_at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        session.created_at = session.updated_at;
        let sandbox = CustodySandbox::insert(store, session, layout);
        (sandbox.session_id, sandbox)
    }

    /// Hub #3030: phase 1 runs no subprocess and names what git must answer;
    /// phase 3 archives from those facts.
    #[test]
    fn plan_names_the_git_probes_and_finish_archives_from_their_facts() {
        let (mut store, project) = fixture();
        let (leaf, _sandbox) = sandboxed_leaf(&mut store, project, SandboxLayout::Linked);
        let RetentionPlan::Probe(needs) = store.retention_plan_one(leaf, 24).unwrap() else {
            panic!("a leaf that passes the database gates waits for git");
        };
        assert!(needs.live_worktree && needs.delivery && !needs.is_empty());
        // Phase 1 changed nothing.
        assert_eq!(
            store.get_session(leaf).unwrap().unwrap().status,
            SessionStatus::Completed
        );
        let facts = needs.probe();
        assert_eq!(facts.worktree_clean, Some(true));
        assert_eq!(facts.delivered, Some(Some(true)));
        assert_eq!(store.retention_finish_one(leaf, 24, &facts).unwrap(), None);
        assert_eq!(
            store.get_session(leaf).unwrap().unwrap().status,
            SessionStatus::Archived
        );
    }

    /// The IMMEDIATE re-check keeps every gate: a hold that arrives after the
    /// probe, or probed facts that describe another root, stop the archive.
    #[test]
    fn finish_rechecks_every_gate_and_refuses_facts_for_another_root() {
        let (mut store, project) = fixture();
        let (leaf, _sandbox) = sandboxed_leaf(&mut store, project, SandboxLayout::Linked);
        let RetentionPlan::Probe(needs) = store.retention_plan_one(leaf, 24).unwrap() else {
            panic!("expected a probe plan");
        };
        let facts = needs.probe();

        // Facts probed for a different root are stale, not trusted.
        let other = tempfile::tempdir().unwrap();
        let mut elsewhere = facts.clone();
        elsewhere.root = Some(other.path().to_path_buf());
        assert_eq!(
            store.retention_finish_one(leaf, 24, &elsewhere).unwrap(),
            Some("probe_stale")
        );
        // A missing fact is stale too.
        assert_eq!(
            store
                .retention_finish_one(leaf, 24, &RetentionGitFacts::default())
                .unwrap(),
            Some("probe_stale")
        );

        // An operator pin placed between the probe and the update holds it.
        store.toggle_session_pin(leaf).unwrap();
        assert!(
            store
                .retention_finish_one(leaf, 24, &facts)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store.get_session(leaf).unwrap().unwrap().status,
            SessionStatus::Completed
        );
        store.toggle_session_pin(leaf).unwrap();
        assert_eq!(store.retention_finish_one(leaf, 24, &facts).unwrap(), None);
    }

    /// A candidate held by a database gate never reaches git, and a leaf with
    /// no worktree needs no probe at all.
    #[test]
    fn database_holds_and_worktreeless_leaves_need_no_probe() {
        let (store, project) = fixture();
        let pinned = old_leaf(&store, project);
        file_issue(&store, project, pinned);
        store.toggle_session_pin(pinned).unwrap();
        assert!(matches!(
            store.retention_plan_one(pinned, 24).unwrap(),
            RetentionPlan::Held(_)
        ));
        let filed = old_leaf(&store, project);
        file_issue(&store, project, filed);
        let RetentionPlan::Probe(needs) = store.retention_plan_one(filed, 24).unwrap() else {
            panic!("a filed leaf passes the database gates");
        };
        assert!(needs.is_empty());
        assert_eq!(
            store
                .retention_finish_one(filed, 24, &needs.probe())
                .unwrap(),
            None
        );
    }

    #[test]
    fn input_fingerprint_changes_with_a_gate_input_and_not_without_one() {
        let (store, project) = fixture();
        let leaf = old_leaf(&store, project);
        let other = old_leaf(&store, project);
        let before = store.retention_input_fingerprint(leaf, 24).unwrap();
        assert_eq!(before, store.retention_input_fingerprint(leaf, 24).unwrap());
        assert_ne!(before, store.retention_input_fingerprint(leaf, 72).unwrap());
        store.toggle_session_pin(other).unwrap();
        assert_eq!(
            before,
            store.retention_input_fingerprint(leaf, 24).unwrap(),
            "another session's change is not this candidate's input"
        );
        file_issue(&store, project, leaf);
        let filed = store.retention_input_fingerprint(leaf, 24).unwrap();
        assert_ne!(before, filed);
        store.toggle_session_pin(leaf).unwrap();
        let pinned = store.retention_input_fingerprint(leaf, 24).unwrap();
        assert_ne!(filed, pinned);
        store.record_manager_operator_pause(leaf, true).unwrap();
        assert_ne!(pinned, store.retention_input_fingerprint(leaf, 24).unwrap());
    }
    #[test]
    fn container_fingerprint_tracks_nested_descendant_status_and_membership() {
        let (store, project) = fixture();
        let root = old_leaf(&store, project);
        let child = old_leaf(&store, project);
        let grandchild = old_leaf(&store, project);
        store
            .conn
            .execute(
                "UPDATE sessions SET session_kind='Group' WHERE id=?1",
                [root.to_string()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET session_kind='Epic',parent_id=?2 WHERE id=?1",
                params![child.to_string(), root.to_string()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET parent_id=?2 WHERE id=?1",
                params![grandchild.to_string(), child.to_string()],
            )
            .unwrap();
        assert_eq!(
            store.retention_plan_one(root, 24).unwrap(),
            RetentionPlan::Held("children_live")
        );
        let before = store.retention_input_fingerprint(root, 24).unwrap();
        assert_eq!(before, store.retention_input_fingerprint(root, 24).unwrap());
        store
            .update_session_status(grandchild, SessionStatus::Archived)
            .unwrap();
        let nested = store.retention_input_fingerprint(root, 24).unwrap();
        assert_ne!(before, nested);
        store
            .update_session_status(child, SessionStatus::Archived)
            .unwrap();
        let finished = store.retention_input_fingerprint(root, 24).unwrap();
        assert_ne!(nested, finished);
        assert!(matches!(
            store.retention_plan_one(root, 24).unwrap(),
            RetentionPlan::Probe(_)
        ));
        store
            .conn
            .execute(
                "UPDATE sessions SET parent_id=NULL WHERE id=?1",
                [grandchild.to_string()],
            )
            .unwrap();
        assert_ne!(
            finished,
            store.retention_input_fingerprint(root, 24).unwrap()
        );
        assert_eq!(store.retention_archive_one(root, 24).unwrap(), None);
    }
}
