//! One durable, read-only authority snapshot for startup guidance and catalogs.
//!
//! S1 exposes the projection; S2/S3 consume it at provider and discovery
//! boundaries. A pending publication retains the worker baseline. Every
//! mutating call still passes its existing target-specific guard.

use crate::error::{DaemonError, Result};
use crate::store::Store;
use rsi_common::agent_control_schema::{AgentControlVerbV1 as Verb, agent_control_catalog_v1};
use rsi_common::harness_manager_v2::{
    AgentSubmitReviewReceiptRequestV1, HarnessManagerPolicyConfigV2, ManagerActionKindV2 as Action,
    ManagerCapabilityV2 as Capability, ManagerOperatingModeV2, ManagerReviewVerdictV1,
};
use rsi_common::manager_operator_delegation::{
    DAEMON_SETTINGS_OPERATOR_METHODS, OPERATOR_DELEGATION_METHODS, STORAGE_CONTROL_OPERATOR_METHODS,
};
use rsi_common::types::{Session, SessionKind, SessionStatus};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// This is an advertisement, never an authorization grant. Callers must
/// refresh it after a revision change and keep server-side guards on calls.
#[derive(Debug, Clone)]
pub struct AgentAuthorityProjection {
    pub revision: String,
    pub pending: bool,
    /// #6173: why `pending` is set, when the projection knows the blocking
    /// publication (today only a manager seat waiting for its rotation or
    /// `succeed_manager` to publish). `None` otherwise.
    pub pending_reason: Option<String>,
    pub is_lead: bool,
    pub is_manager: bool,
    pub is_reviewer: bool,
    /// #872: the caller is the active global manager seat.
    pub is_global_manager: bool,
    pub verbs: Vec<Verb>,
    pub update_variants: Vec<&'static str>,
    pub control_actions: Vec<Action>,
    pub prepared_actions: Vec<&'static str>,
    pub delegated_operator_methods: Vec<&'static str>,
    pub guidance_ids: Vec<&'static str>,
}

pub const ACTIONS: &[(Action, Capability)] = &[
    (Action::SucceedManager, Capability::SelfSuccession),
    (Action::ResumeLead, Capability::LeadControl),
    (Action::PauseLead, Capability::LeadControl),
    (Action::RetryLead, Capability::LeadControl),
    (Action::ReplaceLead, Capability::LeadControl),
    (Action::SettleUncertainAction, Capability::LeadControl),
    (Action::RetireLeadContinuations, Capability::LeadControl),
    (Action::CreateContainer, Capability::Topology),
    (Action::UpdateContainer, Capability::Topology),
    (Action::ArchiveContainer, Capability::Topology),
    (Action::DeleteContainer, Capability::Topology),
    (Action::RestoreContainer, Capability::Topology),
    (Action::CreateSession, Capability::SessionCreate),
    (Action::WithdrawQueuedCreate, Capability::SessionCreate),
    (Action::AssignLead, Capability::LeadAssign),
    (Action::Integrate, Capability::GitEffect),
    (Action::ArchiveSession, Capability::SessionControl),
    (Action::RestoreSession, Capability::SessionControl),
    (Action::UpdateSession, Capability::SessionControl),
    (Action::OperatorCall, Capability::OperatorDelegation),
];

/// #1235: capabilities the global arm withholds in S1 (the store refuses them
/// with `manager_v2_capability_denied`), so the catalog never lists them.
const GLOBAL_WITHHELD: &[Capability] = &[
    Capability::SelfSuccession,
    Capability::GitEffect,
    Capability::OperatorDelegation,
    Capability::StorageControl,
    Capability::DaemonSettings,
    Capability::MainPromotion,
];

/// #1235: update variants the global arm does not drive in S1.
const GLOBAL_WITHHELD_UPDATES: &[&str] = &[
    "request_review",
    "migration",
    "migration_transfer",
    "migration_release",
];

const PREPARED: &[(&str, Capability)] = &[
    ("resume_lead", Capability::LeadControl),
    ("pause_lead", Capability::LeadControl),
    ("retry_lead", Capability::LeadControl),
    ("replace_lead", Capability::LeadControl),
    ("create_session", Capability::SessionCreate),
    ("assign_lead", Capability::LeadAssign),
];

#[derive(Clone, Copy)]
enum UpdateRole {
    Manager,
    Lead,
    Either,
}

const UPDATES: &[(&str, Capability, Option<Capability>, UpdateRole)] = {
    use Capability::{Integration, SessionCreate, WorkPlan};
    use UpdateRole::{Either, Lead, Manager};
    &[
        ("work", WorkPlan, None, Manager),
        ("stage", WorkPlan, None, Either),
        ("dependency", WorkPlan, None, Manager),
        ("ownership", WorkPlan, None, Manager),
        ("migration", WorkPlan, None, Manager),
        ("migration_transfer", WorkPlan, None, Manager),
        ("migration_release", WorkPlan, None, Manager),
        ("request_review", WorkPlan, Some(SessionCreate), Either),
        ("accept", WorkPlan, None, Either),
        ("integration", Integration, None, Either),
        ("request", WorkPlan, None, Lead),
        ("request_withdraw", WorkPlan, None, Manager),
        ("decision", WorkPlan, None, Either),
        ("decision_ruling", WorkPlan, None, Manager),
        ("decision_withdraw", WorkPlan, None, Manager),
        ("handoff", WorkPlan, None, Manager),
    ]
};

pub fn permitted_updates(
    capabilities: &[Capability],
    manager: bool,
    managed_lead: bool,
) -> Vec<&'static str> {
    UPDATES
        .iter()
        .filter_map(|(name, capability, extra, role)| {
            let role_allowed = match role {
                UpdateRole::Manager => manager,
                UpdateRole::Lead => managed_lead,
                UpdateRole::Either => manager || managed_lead,
            };
            (role_allowed
                && capabilities.contains(capability)
                && extra.is_none_or(|required| capabilities.contains(&required)))
            .then_some(*name)
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromoteMainSeat {
    NotManager,
    NoProject,
    NoCapability,
    NotExecuting,
    Ready { project: Uuid },
}

#[derive(Default)]
pub struct VerbRights {
    pub lead: bool,
    pub managed_lead: bool,
    pub managed_worker: bool,
    pub manager: bool,
    // #9254: the appointed project seat itself, not an area seat limited to part of the project.
    pub project_seat: bool,
    pub reviewer: bool,
    pub issue_lead: bool,
    pub issue_manager: bool,
    pub initiative_creator: bool,
    /// #1235: Issue reads only (a Status-mode global project policy).
    pub issue_reader: bool,
    /// #1235: the global seat's project-manager reads (progress, inspect,
    /// action receipts) inside its grant.
    pub portfolio_reader: bool,
    /// #1235: the global seat lands from an in-reach session's sandbox.
    pub portfolio_lander: bool,
    /// A worker bound to one Issue by `AgentManagerLaunchIssueWorker`, or a
    /// live topology session node bound to its input Issue (#6093).
    pub issue_bound: bool,
    /// #1284/#1878: live binding permits body appends and project summary searches;
    /// a live topology node binding permits handoff records only (#6093).
    pub issue_bound_writer: bool,
    /// #2448: a session node of a live topology execution attempt may run
    /// the project summary dedupe search of `AgentListIssues`, nothing more.
    pub topology_node: bool,
    pub verified_node: bool,
    /// #2982: the caller is the active reviewer of a topology review
    /// assignment, so it may read that assignment's execution (and nothing
    /// else of the topology family).
    pub topology_reviewer: bool,
    pub session_create: bool,
    pub work_writer: bool,
    pub control: bool,
    pub prepared: bool,
    pub topology_manager: bool,
    pub deploy: bool,
    pub main_promotion: bool,
    pub host_preset: bool,
    pub global_manager: bool,
    /// #1626: an Execute-mode, unpaused project manager or portfolio seat may
    /// register and edit projects inside its coverage.
    pub project_admin: bool,
    pub storage_control: bool,
    pub global_reporter: bool,
    /// #1238: the caller holds a manager node seat (area, project or
    /// portfolio), so it may report up and send down.
    pub tier_seat: bool,
    /// #1238: an Epic lead in a project with no live PM that a portfolio node
    /// covers: its `AgentManagerNotify` goes to that node.
    pub portfolio_lead: bool,
}

/// Whether every live leaf session holds `verb` regardless of role. This is
/// the baseline a pending role publication keeps advertising.
pub fn is_baseline_verb(verb: Verb) -> bool {
    permitted_verb(verb, &VerbRights::default())
}

pub fn permitted_verb(verb: Verb, rights: &VerbRights) -> bool {
    match verb {
        Verb::SpawnChild | Verb::ArchiveChild => rights.lead,
        // #7552: a portfolio seat (the global manager is one) passes its own
        // seat too; the daemon queues its rotation instead of an Epic reservation.
        Verb::ReserveSuccessor => rights.lead || rights.global_manager,
        Verb::GetAuthorityCatalog | Verb::Codegraph(_) => true,
        Verb::GetProgress
        | Verb::SendMessage
        | Verb::GetStatus
        | Verb::Halt
        | Verb::ContinueChild
        | Verb::ListWakes
        | Verb::ReadSessionEvents
        | Verb::CreateIssue
        | Verb::SubmitJob
        | Verb::GetConsultResult
        | Verb::GetJob
        | Verb::ListJobs
        | Verb::CancelJob
        // #2311: every live leaf lists the workers it launched; a project's
        // manager or portfolio seat lists the project. The daemon checks the scope.
        | Verb::WorkerRoster
        // #5232: every live session reads the scorecard of the projects it can
        // see (its own, plus a portfolio seat's grant). The daemon checks the scope.
        | Verb::GetScorecard
        // #2267: every live leaf may run `validate_only` to check a definition it
        // designs; the daemon refuses every write to a caller without a manager
        // or Epic-lead topology scope, so this grants no write.
        | Verb::TopologyUpsert
        // Hub #6637: every live sandboxed session publishes its own branch; the
        // daemon refuses a caller without live custody and any other session.
        | Verb::PublishSource | Verb::PublishCanvas | Verb::GetSeatMcp => true,
        // #8504: the daemon verifies a node session's commit, so the node parks on no wake and judges no red itself.
        Verb::ScheduleWake | Verb::CancelWake | Verb::QueryFailureSignatures => !rights.verified_node,
        Verb::GetIssue => {
            rights.issue_lead || rights.issue_manager || rights.issue_reader || rights.issue_bound
        }
        // #8494: dependency edges are the manager's dispatch order, never a lead's.
        Verb::SetIssueDependency => rights.issue_manager,
        Verb::ListIssues => {
            rights.issue_lead
                || rights.issue_manager
                || rights.issue_reader
                || rights.issue_bound_writer
                || rights.topology_node
                // #2677: a bound reviewer dedupes before it files a process Issue.
                || rights.reviewer
        }
        Verb::ListIssueEvents => {
            rights.issue_lead || rights.issue_manager || rights.issue_reader
        }
        Verb::UpdateIssue => rights.issue_lead || rights.issue_manager || rights.issue_bound_writer,
        Verb::UpdateIssueStatus | Verb::ArchiveIssue | Verb::RestoreIssue => {
            rights.issue_lead || rights.issue_manager
        }
        // #5435: initiatives follow the guarded Issue authority of their project.
        Verb::ListInitiatives => rights.issue_lead || rights.issue_manager || rights.issue_reader,
        // #8668: creating one is the appointed manager's alone; an Epic lead may only coordinate.
        Verb::CreateInitiative | Verb::DispatchScope | Verb::DispatchPreview => rights.initiative_creator,
        Verb::PostInitiativeUpdate | Verb::LinkInitiativeIssue => {
            rights.issue_lead || rights.issue_manager
        }
        Verb::ManagerInbox => rights.managed_lead || rights.manager,
        Verb::ManagerReply => rights.managed_lead,
        Verb::ManagerNotify => rights.managed_lead || rights.portfolio_lead,
        Verb::EnqueueLandingSource => rights.lead || rights.manager || rights.portfolio_lander,
        // #1964: the enqueue rule, plus a Status-mode portfolio seat for the
        // read. The daemon narrows each call to the caller's own entries.
        Verb::ListRollingQueue => rights.lead || rights.manager || rights.portfolio_reader,
        Verb::CancelRollingQueueEntry => {
            rights.lead || rights.manager || rights.portfolio_lander
        }
        // #2310: a read of a worker's job receipt before enqueue; the daemon narrows
        // each call to the caller's own scope.
        Verb::CheckLandingCandidate => rights.lead || rights.manager || rights.portfolio_reader,
        // #4049: a portfolio seat reads the same secret-free report (read-only;
        // the daemon narrows a named project to the seat's grant).
        Verb::GetDaemonInfo | Verb::GetProviderStatus | Verb::PreviewMcpConnectors => {
            rights.lead || rights.manager || rights.portfolio_reader
        }
        // #8720: a portfolio seat in Execute mode sends down; only a manager reports up.
        Verb::SendSatelliteMessage => rights.manager || rights.portfolio_lander,
        Verb::ReportToHub => rights.manager,
        Verb::SetKnownRedPolicy => rights.project_seat,
        Verb::RequestDeploy | Verb::PushSatelliteManagerPolicy | Verb::ReseatSatelliteManager => {
            rights.deploy
        }
        Verb::PromoteMain => rights.main_promotion,
        Verb::SwitchHostPreset => rights.host_preset,
        Verb::ManagerWorkView => rights.managed_worker,
        Verb::ManagerProgress | Verb::ManagerInspect | Verb::ManagerGetAction
            if rights.portfolio_reader =>
        {
            true
        }
        // #1238: a portfolio seat rules or forwards the escalation hops
        // addressed to it.
        Verb::ManagerListEscalations | Verb::ManagerResolveEscalation if rights.global_manager => {
            true
        }
        Verb::ManagerProgress
        | Verb::ManagerSend
        | Verb::ManagerInspect
        | Verb::ManagerDelegateNode
        | Verb::ManagerEscalate
        | Verb::ManagerListEscalations
        | Verb::ManagerResolveEscalation
        | Verb::ManagerGetAction => rights.manager,
        Verb::ManagerUpdate => rights.work_writer,
        Verb::ManagerControl => rights.control,
        Verb::ManagerPrepareControl | Verb::ManagerCommitPreparedControl => rights.prepared,
        Verb::SubmitReviewReceipt => rights.reviewer,
        // #8687: the store narrows this to the current project manager.
        Verb::ManagerLaunchIssueReview => rights.manager,
        Verb::GlobalOverview
        | Verb::GlobalSend
        | Verb::GlobalAppointManager
        // #1239: any portfolio node seat delegates to its children.
        | Verb::ManagerAppointChild
        | Verb::ManagerRevokeChild => rights.global_manager,
        Verb::CreateProject | Verb::UpdateProject => rights.project_admin,
        Verb::ListSourceWorktreeCohorts
        | Verb::AuditSourceWorktreeCohort
        | Verb::ApplySourceWorktreeCohort
        | Verb::GetSourceWorktreeSettlementRun => rights.storage_control,
        Verb::ReportToGlobal => rights.global_reporter,
        // #1747: any manager node seat writes the operator to-do list; the
        // daemon derives the item's scope from the seat, never from the request.
        Verb::ReportUp
        | Verb::SendDown
        | Verb::ManagerOverview
        | Verb::OperatorTodoUpsert
        | Verb::OperatorTodoClose
        | Verb::OperatorTodoList
        // #2649: a manager seat relays standing directives below its own scope;
        // the store re-derives the covered scope from the seat on every write.
        | Verb::StandingDirective => rights.tier_seat,
        Verb::TopologyList
        | Verb::TopologyGet
        | Verb::TopologyExecute
        | Verb::TopologyInterrupt
        | Verb::TopologyResolveAttempt => rights.lead || rights.topology_manager,
        // #7217: a manager holding the Automation capability files and lists topology
        // variants; the daemon refuses anyone else, and never approves.
        Verb::TopologyVariant => rights.topology_manager,
        // #7217 S2: the same managers create and run experiments over approved digests.
        Verb::TopologyExperiment => rights.topology_manager,
        // #2982: an assigned topology reviewer reads its own execution's
        // evidence; the daemon checks the execution on every call.
        Verb::TopologyGetExecution => {
            rights.lead || rights.topology_manager || rights.topology_reviewer
        }
    }
}

impl Store {
    /// #2448: the project of the live topology execution that `session` is a
    /// session node of: its attempt is reserved, launching, running or
    /// waiting and the execution is accepted, running or blocked. The
    /// execution's own project wins, else the node session's. Read from rows
    /// each time; `None` for any other session.
    pub fn is_live_verified_node(&self, session: Uuid) -> Result<bool> {
        Self::live_verified_node_on(&self.conn, session)
    }

    // #8504: a live session node whose step is require_verified; the daemon verifies its commit, so it parks on no wake.
    pub(crate) fn live_verified_node_on(conn: &Connection, session: Uuid) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM topology_node_attempts a \
             JOIN topology_executions e ON e.id=a.execution_id \
             WHERE a.session_id=?1 AND a.node_kind='session' \
               AND a.status IN ('reserved','launching','running','waiting') \
               AND e.status IN ('accepted','running','blocked') \
               AND json_extract(json_extract(e.definition_json,'$.metadata.topology_steps'), \
                     '$.\"' || a.node_id || '\".require_verified')=1)",
            [session.to_string()],
            |row| row.get(0),
        )?)
    }

    // #9043: the session of a `require_verified` node attempt, live or settled. The daemon verifies its commit and continues it itself (#2263), so the no-result nudge only spends a turn the node's executor already owns.
    pub(crate) fn verified_node_session_on(conn: &Connection, session: Uuid) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM topology_node_attempts a \
             JOIN topology_executions e ON e.id=a.execution_id \
             WHERE a.session_id=?1 AND a.node_kind='session' \
               AND json_extract(json_extract(e.definition_json,'$.metadata.topology_steps'), \
                     '$.\"' || a.node_id || '\".require_verified')=1)",
            [session.to_string()],
            |row| row.get(0),
        )?)
    }

    // #8879: a live session node declared build_free submits no build or test job.
    pub fn is_live_build_free_node(&self, session: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM topology_node_attempts a \
             JOIN topology_executions e ON e.id=a.execution_id \
             WHERE a.session_id=?1 AND a.node_kind='session' \
               AND a.status IN ('reserved','launching','running','waiting') \
               AND e.status IN ('accepted','running','blocked') \
               AND a.node_id IN (SELECT value FROM json_each( \
                     json_extract(e.definition_json,'$.metadata.topology_build_free'))))",
            [session.to_string()],
            |row| row.get(0),
        )?)
    }

    pub fn refuse_verified_node_control(&self, session: Uuid, control: &str) -> Result<()> {
        if self.is_live_verified_node(session)? {
            return Err(DaemonError::PolicyDenied(format!(
                "{}: {control} is not available to a verified topology node session; the daemon \
                 verifies its commit when its turn ends",
                rsi_common::verdict::NODE_CONTROL_DAEMON_VERIFIED
            )));
        }
        Ok(())
    }

    pub(crate) fn live_topology_node_project_on(
        conn: &Connection,
        session: Uuid,
    ) -> Result<Option<Uuid>> {
        let project: Option<Option<String>> = conn
            .query_row(
                "SELECT COALESCE(e.project_id, s.project_id)
             FROM topology_node_attempts a
             JOIN topology_executions e ON e.id=a.execution_id
             JOIN sessions s ON s.id=a.session_id
             WHERE a.session_id=?1 AND a.node_kind='session'
               AND a.status IN ('reserved','launching','running','waiting')
               AND e.status IN ('accepted','running','blocked')
             LIMIT 1",
                [session.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(project.flatten().and_then(|raw| Uuid::parse_str(&raw).ok()))
    }

    /// #2982: whether `session` is the active reviewer of a review assignment
    /// that serves a topology attempt (of `execution` when named, else of any
    /// execution). Read from rows each time: the assignment must be `active`
    /// and carry the `topology_attempt_id` the executor recorded, and that
    /// attempt must belong to the execution.
    pub fn topology_review_assignment_on(
        conn: &Connection,
        session: Uuid,
        execution: Option<Uuid>,
    ) -> Result<bool> {
        Ok(conn
            .query_row(
                "SELECT 1 FROM manager_review_assignments a
                   JOIN topology_node_attempts t
                     ON t.id=json_extract(a.request_json,'$.topology_attempt_id')
                  WHERE a.reviewer_session_id=?1 AND a.state='active'
                    AND (?2 IS NULL OR t.execution_id=?2)
                  LIMIT 1",
                params![session.to_string(), execution.map(|id| id.to_string())],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// #2677: the project of the live review assignment `session` is the
    /// active reviewer of (the assignment row's own project). Read from rows
    /// each time; `None` for any other session. It scopes the title-search
    /// dedupe read a reviewer holds before it files a process Issue.
    pub(crate) fn live_review_assignment_project_on(
        conn: &Connection,
        session: Uuid,
    ) -> Result<Option<Uuid>> {
        let project: Option<String> = conn
            .query_row(
                "SELECT project_id FROM manager_review_assignments \
                 WHERE reviewer_session_id=?1 AND state='active' \
                 ORDER BY updated_at DESC,assignment_id DESC LIMIT 1",
                [session.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(project.and_then(|raw| Uuid::parse_str(&raw).ok()))
    }

    /// #701: the caller a fence from [`Self::agent_authority_fence`] was
    /// resolved for, or `None` for a string that is not such a fence. A durable
    /// operation that outlives a seat rotation compares this with its current
    /// owner to tell a moved seat from a changed grant.
    #[must_use]
    pub fn authority_fence_caller(fence: &str) -> Option<Uuid> {
        let body: serde_json::Value = serde_json::from_str(fence.strip_prefix("v1:")?).ok()?;
        Uuid::parse_str(body.get("caller")?.as_str()?).ok()
    }

    fn live_caller_session(&self, caller: Uuid) -> Result<Session> {
        self.get_session(caller)?
            .filter(|s| {
                rsi_common::is_leaf_kind(s.session_kind)
                    && !matches!(s.status, SessionStatus::Archived | SessionStatus::Deleted)
            })
            .ok_or_else(|| DaemonError::InvalidParam("agent_authority_caller_unavailable".into()))
    }

    fn covering_portfolio_summary(&self, project_id: Option<Uuid>) -> Result<Option<(i64, Uuid)>> {
        Ok(project_id
            .map(|project| self.covering_portfolio_grant(project))
            .transpose()?
            .flatten()
            .map(|record| (record.grant.grant_version, record.grant.seat_session_id)))
    }

    /// #1277-#1279: the stable authority fence of `caller` (and, for a verb
    /// that acts on another session's sandbox, its `target`). It names the
    /// grant epoch and version, never a volatile field such as a timestamp,
    /// so an effect that re-resolves it under the store lock refuses exactly
    /// when the admitted authority changed (a revoked, replaced or rotated
    /// grant, a retired seat, a moved project).
    ///
    /// # Errors
    /// `agent_authority_caller_unavailable` for a caller that is not a live
    /// leaf, or a persistence error.
    pub fn agent_authority_fence(&self, caller: Uuid, target: Option<Uuid>) -> Result<String> {
        let _snapshot = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let session = self.live_caller_session(caller)?;
        let policy_key = |g: HarnessManagerPolicyConfigV2| {
            (
                g.manager_session_id,
                g.scope_version,
                g.row_version,
                g.revoked,
            )
        };
        let lead = match session.parent_id {
            Some(parent) => self
                .get_session(parent)?
                .filter(|epic| epic.session_kind == SessionKind::Epic)
                .map(|epic| (epic.id, epic.lead_session_id, epic.project_id)),
            None => None,
        };
        let (manager, policy) = match session.project_id {
            Some(project) => (
                self.get_harness_manager(project)?
                    .map(|c| (c.manager_session_id, c.current_session_id, c.row_version)),
                self.get_harness_manager_policy(project)?.map(policy_key),
            ),
            None => (None, None),
        };
        let seat_grant = self
            .portfolio_seat_grant(caller)?
            .map(|grant| (grant.grant_id, grant.grant_version, grant.seat_session_id));
        let area = self
            .manager_area_authority_current(caller)
            .ok()
            .flatten()
            .map(|a| {
                (
                    a.config.manager_session_id,
                    a.config.row_version,
                    a.grant.manager_session_id,
                    a.grant.scope_version,
                    a.grant.row_version,
                )
            });
        let target = match target {
            Some(target) => self
                .manager_session_control_scope(caller, target, false)?
                .map(|scope| {
                    let grant = self
                        .manager_policy_for_config(&scope.config)
                        .ok()
                        .flatten()
                        .map(policy_key);
                    (
                        scope.target.id,
                        scope.target.project_id,
                        scope.config.manager_session_id,
                        scope.config.current_session_id,
                        scope.config.row_version,
                        grant,
                    )
                }),
            None => None,
        };
        let covering = self.covering_portfolio_summary(session.project_id)?;
        Ok(format!(
            "v1:{}",
            json!({
                "caller": caller,
                "project": session.project_id,
                "lead": lead,
                "manager": manager,
                "policy": policy,
                "seat_grant": seat_grant,
                "covering": covering,
                "area": area,
                "target": target,
            })
        ))
    }

    // #8536: a revoked seat keeps `is_manager` for its reads; releasing a hold needs the appointment itself.
    /// # Errors
    /// An unavailable caller or a persistence error.
    pub fn holds_live_appointment(&self, caller: Uuid) -> Result<bool> {
        let projection = self.agent_authority_projection(caller)?;
        if projection.is_global_manager {
            return Ok(true);
        }
        if !projection.is_manager {
            return Ok(false);
        }
        if self
            .manager_area_authority_current(caller)
            .ok()
            .flatten()
            .is_some()
        {
            return Ok(true);
        }
        let project = self
            .get_session(caller)?
            .and_then(|session| session.project_id);
        Ok(project
            .map(|project| self.get_harness_manager(project))
            .transpose()?
            .flatten()
            .is_some_and(|config| !config.is_revoked()))
    }

    /// # Errors
    /// An unavailable caller or a persistence error.
    pub fn promote_main_seat(&self, caller: Uuid) -> Result<PromoteMainSeat> {
        let session = self.live_caller_session(caller)?;
        if self.portfolio_seat_grant(caller)?.is_some() {
            return Ok(PromoteMainSeat::NotManager);
        }
        if self.manager_area_authority_current(caller)?.is_some() {
            return Ok(PromoteMainSeat::NotManager);
        }
        let Some(project) = session.project_id else {
            return Ok(PromoteMainSeat::NotManager);
        };
        let Some(config) = self.get_harness_manager(project)? else {
            return Ok(PromoteMainSeat::NotManager);
        };
        if config.current_session_id != Some(caller) {
            return Ok(PromoteMainSeat::NotManager);
        }
        let Some(grant) = self.get_harness_manager_policy(project)? else {
            return Ok(PromoteMainSeat::NotManager);
        };
        if grant.revoked
            || grant.manager_session_id != config.manager_session_id
            || grant.scope_version != config.row_version
        {
            return Ok(PromoteMainSeat::NotManager);
        }
        if !grant
            .policy
            .capabilities
            .contains(&Capability::MainPromotion)
        {
            return Ok(PromoteMainSeat::NoCapability);
        }
        if grant.policy.mode != ManagerOperatingModeV2::Execute || grant.policy.paused {
            return Ok(PromoteMainSeat::NotExecuting);
        }
        Ok(PromoteMainSeat::Ready { project })
    }

    /// Resolve one coherent SQLite read. No role, capability or caller identity
    /// is accepted from request JSON; `caller` is transport-bound upstream.
    pub fn agent_authority_projection(&self, caller: Uuid) -> Result<AgentAuthorityProjection> {
        let _snapshot = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let session = self.live_caller_session(caller)?;

        let parent = session
            .parent_id
            .map(|id| self.get_session(id))
            .transpose()?
            .flatten();
        let is_lead = parent.as_ref().is_some_and(|epic| {
            epic.session_kind == SessionKind::Epic
                && epic.lead_session_id == Some(caller)
                && epic.project_id == session.project_id
                && !matches!(
                    epic.status,
                    SessionStatus::Archived | SessionStatus::Deleted
                )
        });
        let issue_lead = if is_lead {
            match Store::resolve_agent_issue_authority_tx(&_snapshot, caller) {
                Ok(_) => true,
                Err(DaemonError::PolicyDenied(_)) => false,
                Err(error) => return Err(error),
            }
        } else {
            false
        };
        let mut pending = session.status == SessionStatus::Starting
            && parent.as_ref().is_some_and(|epic| {
                epic.session_kind == SessionKind::Epic && epic.lead_session_id.is_none()
            });

        let area = self.manager_area_authority_current(caller).ok().flatten();
        pending &= area.is_none();
        let config = session
            .project_id
            .map(|project| self.get_harness_manager(project))
            .transpose()?
            .flatten();
        let config = area.as_ref().map(|a| a.config.clone()).or(config);
        let grant = session
            .project_id
            .map(|project| self.get_harness_manager_policy(project))
            .transpose()?
            .flatten();
        let grant = area.as_ref().map(|a| a.grant.clone()).or(grant);
        let is_manager = config
            .as_ref()
            .is_some_and(|c| c.current_session_id == Some(caller));
        // #6173: a successor of the project's current manager seat (a context
        // rotation or `succeed_manager` candidate) runs before its publication
        // commits. Until then it is not the seat; say so, instead of reading as
        // a settled worker.
        let seat_publication = match config.as_ref().and_then(|c| c.current_session_id) {
            Some(seat) if !is_manager && area.is_none() && session.continued_from == Some(seat) => {
                self.manager_seat_publication_pending(seat, &session)?
                    .then_some(seat)
            }
            _ => None,
        };
        let pending_reason = seat_publication.map(|seat| {
            format!(
                "manager_seat_publication_pending: this session continues manager seat {seat}; \
                 the seat, its policy and its wakes move here when that rotation or \
                 succeed_manager publishes. Call AgentGetAuthorityCatalog again shortly"
            )
        });
        pending |= seat_publication.is_some();
        let lead_in_manager_scope = is_lead
            && config.as_ref().is_some_and(|c| {
                c.current_session_id.is_some()
                    && parent
                        .as_ref()
                        .is_some_and(|epic| c.epic_ids.contains(&epic.id))
            });
        let active_grant = grant.as_ref().filter(|g| {
            !g.revoked
                && config.as_ref().is_some_and(|c| {
                    (area.is_some() || g.manager_session_id == c.manager_session_id)
                        && g.scope_version == c.row_version
                })
        });
        let manager_grant = active_grant.filter(|_| is_manager);
        let execute = manager_grant
            .filter(|g| g.policy.mode == ManagerOperatingModeV2::Execute && !g.policy.paused);
        let has = |capability| execute.is_some_and(|g| g.policy.capabilities.contains(&capability));
        let control_actions = ACTIONS
            .iter()
            .filter_map(|(action, capability)| {
                // #1043/#1046: `StorageControl` or `DaemonSettings` alone reach
                // `operator_call` for the methods each unlocks.
                ((has(*capability)
                    || (*action == Action::OperatorCall
                        && (has(Capability::StorageControl) || has(Capability::DaemonSettings))))
                    && (*action != Action::SucceedManager
                        || (session.session_kind == SessionKind::Standard
                            && session.parent_id.is_none())))
                .then_some(*action)
            })
            .collect::<Vec<_>>();
        let prepared_actions = PREPARED
            .iter()
            .filter_map(|(name, capability)| has(*capability).then_some(*name))
            .collect::<Vec<_>>();
        let mut delegated_operator_methods = Vec::new();
        if has(Capability::OperatorDelegation) {
            delegated_operator_methods.extend_from_slice(OPERATOR_DELEGATION_METHODS);
        }
        if has(Capability::StorageControl) {
            delegated_operator_methods.extend_from_slice(STORAGE_CONTROL_OPERATOR_METHODS);
        }
        if has(Capability::DaemonSettings) {
            delegated_operator_methods.extend_from_slice(DAEMON_SETTINGS_OPERATOR_METHODS);
        }
        delegated_operator_methods.sort_unstable();
        let update_variants = active_grant.map_or_else(Vec::new, |g| {
            permitted_updates(&g.policy.capabilities, is_manager, lead_in_manager_scope)
        });

        let managed_worker = if let (Some(project), Some(config), Some(grant)) =
            (session.project_id, &config, &grant)
        {
            if !is_manager
                && config.current_session_id.is_some()
                && !grant.revoked
                && grant.manager_session_id == config.manager_session_id
                && grant.scope_version == config.row_version
            {
                let root = self.manager_lineage_root(caller)?;
                let current_tip = self.manager_lineage_tip(root)? == caller;
                let managed: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM harness_manager_v2_entities \
                     WHERE session_id=?1 AND project_id=?2 AND manager_session_id=?3 \
                     AND scope_version=?4 AND kind='session')",
                    params![
                        root.to_string(),
                        project.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version
                    ],
                    |row| row.get::<_, bool>(0),
                )?;
                if current_tip && managed {
                    match self.manager_v2_descendant_epic(config, caller) {
                        Ok(epic) => config.epic_ids.contains(&epic),
                        Err(DaemonError::InvalidParam(reason))
                            if matches!(
                                reason.as_str(),
                                "manager_v2_epic_out_of_scope" | "manager_v2_session_out_of_scope"
                            ) =>
                        {
                            false
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        // An allocating assignment is a pending role change, never reviewer
        // authority. An active assignment must match this invocation and live
        // custody, as the receipt guard requires at call time.
        let mut reviewer_rows = Vec::new();
        {
            let mut statement = self.conn.prepare(
                "SELECT assignment_id,state,row_version \
                 FROM manager_review_assignments \
                 WHERE reviewer_session_id=?1 AND state IN ('allocating','active') \
                 ORDER BY updated_at DESC,assignment_id DESC LIMIT 65",
            )?;
            let rows = statement.query_map([caller.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                reviewer_rows.push(row?);
            }
        }
        if reviewer_rows.len() > 64 {
            return Err(DaemonError::InvalidParam(
                "agent_authority_reviewer_limit".into(),
            ));
        }
        pending |= reviewer_rows.iter().any(|row| row.1 == "allocating");
        let invocation = self.session_model_invocation_id(caller)?;
        let custody = reviewer_rows
            .iter()
            .any(|row| row.1 == "active")
            .then(|| self.live_custody_for_session(caller))
            .transpose()?;
        let mut is_reviewer = false;
        for row in &reviewer_rows {
            if row.1 == "allocating" {
                continue;
            }
            let assignment_id = Uuid::parse_str(&row.0)
                .map_err(|_| DaemonError::Store("invalid reviewer assignment identity".into()))?;
            match self.prepare_manager_review_submission(
                caller,
                &AgentSubmitReviewReceiptRequestV1 {
                    assignment_id,
                    verdict: ManagerReviewVerdictV1::Accepted,
                    findings: Vec::new(),
                    idempotency_key: "authority-projection".into(),
                },
            ) {
                Ok(_) => is_reviewer = true,
                Err(DaemonError::InvalidParam(_)) | Err(DaemonError::PolicyDenied(_)) => {
                    pending = true;
                }
                Err(error) => return Err(error),
            }
        }

        // #1236: the caller's own portfolio node (one active grant per seat).
        let active_global = self.portfolio_seat_grant(caller)?;
        let is_global_manager = active_global.is_some();
        // The node covering the caller's project decides `AgentReportToGlobal`.
        let covering_global = self.covering_portfolio_summary(session.project_id)?;
        let global_grant_version = (
            active_global
                .as_ref()
                .map(|grant| (grant.grant_version, grant.seat_session_id)),
            covering_global,
        );
        // #1235: the global seat holds the PM verb set its grant's project
        // policy grants (one policy for every covered project in S1). Execute
        // mode lists controls; Status mode lists reads only.
        let global_policy = active_global
            .as_ref()
            .filter(|_| is_global_manager)
            .map(|grant| grant.project_policy.clone());
        let global_executes = global_policy
            .as_ref()
            .is_some_and(|p| p.mode == ManagerOperatingModeV2::Execute && !p.paused);
        let global_has = |capability: Capability| {
            global_executes
                && !GLOBAL_WITHHELD.contains(&capability)
                && global_policy
                    .as_ref()
                    .is_some_and(|p| p.capabilities.contains(&capability))
        };
        let global_issue = global_policy
            .as_ref()
            .is_some_and(|p| p.capabilities.contains(&Capability::IssueCoordinate));
        let mut control_actions = control_actions;
        let mut prepared_actions = prepared_actions;
        let mut update_variants = update_variants;
        if global_executes {
            for (action, capability) in ACTIONS {
                if global_has(*capability) && !control_actions.contains(action) {
                    control_actions.push(*action);
                }
            }
            for (name, capability) in PREPARED {
                if global_has(*capability) && !prepared_actions.contains(name) {
                    prepared_actions.push(*name);
                }
            }
            let capabilities = global_policy
                .as_ref()
                .map(|p| p.capabilities.clone())
                .unwrap_or_default();
            for name in permitted_updates(&capabilities, true, false) {
                if !GLOBAL_WITHHELD_UPDATES.contains(&name) && !update_variants.contains(&name) {
                    update_variants.push(name);
                }
            }
        }
        let topology_issue_bound =
            Self::live_topology_issue_binding_on(&self.conn, caller)?.is_some();
        let rights = VerbRights {
            lead: is_lead,
            managed_lead: lead_in_manager_scope,
            managed_worker,
            manager: is_manager,
            project_seat: is_manager && area.is_none(),
            reviewer: is_reviewer,
            issue_lead,
            issue_manager: manager_grant
                .is_some_and(|g| g.policy.capabilities.contains(&Capability::IssueCoordinate))
                || (global_issue && global_executes),
            initiative_creator: area.is_none()
                && manager_grant
                    .is_some_and(|g| g.policy.capabilities.contains(&Capability::IssueCoordinate)),
            issue_reader: global_issue,
            portfolio_reader: global_policy.is_some(),
            portfolio_lander: global_executes,
            // #6093: a live topology session node is bound to its
            // execution's input Issue (read and handoff record only).
            issue_bound: topology_issue_bound
                || Self::bound_issue_for_worker_on(&self.conn, caller)?.is_some(),
            issue_bound_writer: topology_issue_bound
                || Self::live_issue_binding_for_worker_on(&self.conn, caller)?.is_some(),
            topology_node: Self::live_topology_node_project_on(&self.conn, caller)?.is_some(),
            verified_node: Self::live_verified_node_on(&self.conn, caller)?,
            topology_reviewer: is_reviewer
                && Self::topology_review_assignment_on(&self.conn, caller, None)?,
            session_create: has(Capability::SessionCreate) || global_has(Capability::SessionCreate),
            work_writer: !update_variants.is_empty(),
            control: !control_actions.is_empty(),
            prepared: !prepared_actions.is_empty(),
            deploy: has(Capability::Deploy) || global_has(Capability::Deploy),
            main_promotion: area.is_none() && has(Capability::MainPromotion),
            host_preset: execute.is_some() || global_executes,
            topology_manager: manager_grant
                .is_some_and(|g| g.policy.capabilities.contains(&Capability::Automation))
                || global_has(Capability::Automation),
            global_manager: is_global_manager,
            project_admin: self.agent_project_admin(caller)?,
            storage_control: match self.agent_source_worktree_projects(caller) {
                Ok(_) => true,
                Err(DaemonError::StructuredRpc { data, .. })
                    if data["code"] == "storage_control_not_authorized" =>
                {
                    false
                }
                Err(error) => {
                    tracing::warn!(%caller, %error, "Settlement authority unavailable; omitting storage controls from the catalog");
                    false
                }
            },
            global_reporter: is_manager && self.global_reporter(caller)?,
            tier_seat: self.tier_caller_node(caller)?.is_some(),
            portfolio_lead: is_lead
                && match session.project_id {
                    Some(project) => {
                        self.global_live_manager(project)?.is_none()
                            && super::portfolio_nodes::covering_node_on(&self.conn, project)?
                                .is_some()
                    }
                    None => false,
                },
        };
        let verbs = agent_control_catalog_v1()
            .iter()
            .filter_map(|entry| permitted_verb(entry.verb, &rights).then_some(entry.verb))
            .collect();
        let mut guidance_ids = vec!["common", "worker"];
        if is_lead {
            guidance_ids.push("epic_lead");
        }
        if is_manager {
            guidance_ids.push("manager");
        }
        if is_reviewer {
            guidance_ids.push("assigned_reviewer");
        }
        if is_global_manager {
            guidance_ids.push("global_manager");
            guidance_ids.push("portfolio_manager");
        }
        let facts = json!({
            "caller": caller,
            "status": session.status,
            "session_updated_at": session.updated_at,
            "parent": parent.as_ref().map(|p| (p.id,p.lead_session_id,p.updated_at)),
            "manager": config.as_ref().map(|c| (c.manager_session_id,c.current_session_id,c.row_version)),
            "policy": grant.as_ref().map(|g| (g.row_version,g.revoked,&g.policy)),
            "reviewer": reviewer_rows,
            "invocation": invocation,
            "custody": custody.as_ref().map(|c| (c.custody_id,c.generation,&c.source_commit)),
            "pending": pending,
            "pending_reason": pending_reason,
            "global": global_grant_version,
        });
        let revision = format!(
            "sha256:{}",
            hex::encode(Sha256::digest(serde_json::to_vec(&facts)?))
        );
        Ok(AgentAuthorityProjection {
            revision,
            pending,
            pending_reason,
            is_lead,
            is_manager,
            is_reviewer,
            is_global_manager,
            verbs,
            update_variants,
            control_actions,
            prepared_actions,
            delegated_operator_methods,
            guidance_ids,
        })
    }

    /// #6173: whether `candidate`, which continues the current manager seat
    /// `seat`, is still waiting for that seat change to publish. A candidate
    /// that ended, whose rotation receipt a restoration retired, or whose
    /// `succeed_manager` was finally refused will never publish: it is an
    /// ordinary worker, not pending.
    fn manager_seat_publication_pending(&self, seat: Uuid, candidate: &Session) -> Result<bool> {
        if matches!(
            candidate.status,
            SessionStatus::Failed
                | SessionStatus::Completed
                | SessionStatus::Archived
                | SessionStatus::Deleted
        ) {
            return Ok(false);
        }
        let abandoned: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_rotation_edges
                 WHERE predecessor_session_id=?1 AND successor_session_id=?2
                   AND retired_at IS NOT NULL)
             OR EXISTS(SELECT 1 FROM manager_root_successions
                 WHERE predecessor_session_id=?1 AND candidate_session_id=?2
                   AND state IN ('failed','blocked','revoked'))",
            params![seat.to_string(), candidate.id.to_string()],
            |row| row.get(0),
        )?;
        Ok(!abandoned)
    }
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
mod tests {
    use super::*;
    use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
    use rsi_common::harness_manager_v2::{ConfigureHarnessManagerPolicyRequestV2, ManagerPolicyV2};
    use rsi_common::types::Project;

    struct Seat {
        _dir: tempfile::TempDir,
        store: Store,
        seat: Session,
    }

    /// A project whose appointed manager seat holds an Execute policy.
    fn seat() -> Seat {
        seat_with(vec![Capability::WorkPlan])
    }

    fn seat_with(capabilities: Vec<Capability>) -> Seat {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&dir.path().join("store.db")).unwrap();
        let project = Uuid::new_v4();
        let now = chrono::Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: "seat publication".into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let mut seat = crate::test_support::make_test_session();
        seat.project_id = Some(project);
        seat.status = SessionStatus::Running;
        seat.session_kind = SessionKind::Standard;
        seat.parent_id = None;
        store.insert_session(&seat).unwrap();
        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: project,
                session_id: seat.id,
                epic_ids: None,
                group_ids: vec![],
                expected_row_version: 0,
            })
            .unwrap();
        store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: project,
                expected_scope_version: 1,
                expected_policy_version: 0,
                idempotency_key: "seat-publication".into(),
                policy: ManagerPolicyV2 {
                    mode: ManagerOperatingModeV2::Execute,
                    capabilities,
                    ..Default::default()
                },
            })
            .unwrap();
        Seat {
            _dir: dir,
            store,
            seat,
        }
    }

    fn successor(world: &Seat, status: SessionStatus) -> Uuid {
        let mut row = world.seat.clone();
        row.id = Uuid::new_v4();
        row.status = status;
        row.continued_from = Some(world.seat.id);
        row.rotation_depth += 1;
        world.store.insert_session(&row).unwrap();
        row.id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn create_initiative_is_offered_to_the_appointed_manager_only_8976() {
        let pm = seat_with(vec![Capability::WorkPlan, Capability::IssueCoordinate]);
        let projection = pm.store.agent_authority_projection(pm.seat.id).unwrap();
        assert!(projection.verbs.contains(&Verb::CreateInitiative));
        assert!(projection.verbs.contains(&Verb::DispatchScope));
        assert!(projection.verbs.contains(&Verb::DispatchPreview));
        let get = |project_id| rsi_common::dispatch_scope::DispatchScopeRequest::Get { project_id };
        let own = pm
            .store
            .dispatch_scope_control(Some(pm.seat.id), get(None))
            .unwrap();
        assert_eq!(own["scope"]["mode"], "project");
        assert!(
            pm.store
                .dispatch_scope_control(Some(pm.seat.id), get(Some(Uuid::new_v4())))
                .is_err()
        );
        let plain = seat();
        let projection = plain
            .store
            .agent_authority_projection(plain.seat.id)
            .unwrap();
        assert!(!projection.verbs.contains(&Verb::CreateInitiative));
        assert!(!projection.verbs.contains(&Verb::DispatchScope));
        assert!(
            plain
                .store
                .dispatch_scope_control(Some(plain.seat.id), get(None))
                .is_err()
        );
        let issue_coordinate_seat = VerbRights {
            issue_manager: true,
            ..Default::default()
        };
        assert!(permitted_verb(
            Verb::ListInitiatives,
            &issue_coordinate_seat
        ));
        assert!(!permitted_verb(
            Verb::CreateInitiative,
            &issue_coordinate_seat
        ));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_storage_error_is_not_reported_as_initiative_create_manager_only_8976() {
        let pm = seat_with(vec![Capability::WorkPlan, Capability::IssueCoordinate]);
        assert_eq!(
            pm.store
                .agent_initiative_creator_project(pm.seat.id, None)
                .unwrap(),
            pm.seat.project_id.unwrap()
        );
        pm.store
            .conn
            .execute_batch("PRAGMA foreign_keys=OFF; DROP TABLE harness_manager_v2_policies;")
            .unwrap();
        let error = pm
            .store
            .agent_initiative_creator_project(pm.seat.id, None)
            .unwrap_err();
        assert!(
            !matches!(&error, DaemonError::InvalidParam(code)
                if code == rsi_common::initiatives::INITIATIVE_CREATE_MANAGER_ONLY),
            "{error:?}"
        );
        let stranger = Uuid::new_v4();
        assert!(matches!(
            pm.store.agent_initiative_creator_project(stranger, None),
            Err(DaemonError::InvalidParam(code))
                if code == rsi_common::initiatives::INITIATIVE_CREATE_MANAGER_ONLY
        ));
    }

    /// #6173: a live successor of the seat reads pending and names the seat
    /// it waits for; the seat itself keeps its manager projection.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_live_seat_successor_reads_pending_with_the_seat_it_waits_for_6173() {
        let world = seat();
        let live = successor(&world, SessionStatus::Starting);
        let projection = world.store.agent_authority_projection(live).unwrap();
        assert!(projection.pending);
        let reason = projection.pending_reason.expect("the blocking publication");
        assert!(reason.starts_with("manager_seat_publication_pending"));
        assert!(reason.contains(&world.seat.id.to_string()));
        let seat = world
            .store
            .agent_authority_projection(world.seat.id)
            .unwrap();
        assert!(seat.is_manager);
        assert!(!seat.pending);
        assert_eq!(seat.pending_reason, None);
        assert!(seat.guidance_ids.contains(&"manager"));
    }

    /// #6173: a successor that can no longer publish (it ended, or a
    /// restoration retired its rotation receipt) is a settled worker.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_seat_successor_that_cannot_publish_reads_the_settled_worker_baseline_6173() {
        let world = seat();
        let failed = successor(&world, SessionStatus::Failed);
        let projection = world.store.agent_authority_projection(failed).unwrap();
        assert!(!projection.pending);
        assert_eq!(projection.guidance_ids, ["common", "worker"]);
        let restored = successor(&world, SessionStatus::Running);
        world
            .store
            .conn
            .execute(
                "INSERT INTO harness_manager_rotation_edges
                 (predecessor_session_id,successor_session_id,committed_at,retired_at)
                 VALUES(?1,?2,?3,?3)",
                params![
                    world.seat.id.to_string(),
                    restored.to_string(),
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .unwrap();
        let projection = world.store.agent_authority_projection(restored).unwrap();
        assert!(!projection.pending);
        assert_eq!(projection.pending_reason, None);
        assert_eq!(projection.guidance_ids, ["common", "worker"]);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_topology_node_session_holds_no_wake_and_no_acceptance_job_control_8504() {
        let held = |rights: &VerbRights| -> std::collections::BTreeSet<String> {
            agent_control_catalog_v1()
                .iter()
                .filter(|entry| permitted_verb(entry.verb, rights))
                .map(|entry| format!("{:?}", entry.verb))
                .collect()
        };
        let bound = |verified_node| VerbRights {
            issue_bound: true,
            issue_bound_writer: true,
            topology_node: true,
            verified_node,
            ..Default::default()
        };
        let node = held(&bound(true));
        let expected: std::collections::BTreeSet<String> = held(&bound(false))
            .into_iter()
            .filter(|verb| {
                !matches!(
                    verb.as_str(),
                    "ScheduleWake" | "CancelWake" | "QueryFailureSignatures"
                )
            })
            .collect();
        assert_eq!(node, expected);
        for kept in [
            "SubmitJob",
            "GetJob",
            "PublishSource",
            "GetIssue",
            "UpdateIssue",
            "ListIssues",
        ] {
            assert!(node.contains(kept), "{kept}: {node:?}");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn only_the_appointed_project_manager_with_main_promotion_promotes_main_9279() {
        let pm = seat_with(vec![Capability::WorkPlan, Capability::MainPromotion]);
        let project = pm.seat.project_id.unwrap();
        assert_eq!(
            pm.store.promote_main_seat(pm.seat.id).unwrap(),
            PromoteMainSeat::Ready { project }
        );
        assert!(
            pm.store
                .agent_authority_projection(pm.seat.id)
                .unwrap()
                .verbs
                .contains(&Verb::PromoteMain)
        );

        let plain = seat_with(vec![Capability::WorkPlan]);
        assert_eq!(
            plain.store.promote_main_seat(plain.seat.id).unwrap(),
            PromoteMainSeat::NoCapability
        );
        assert!(
            !plain
                .store
                .agent_authority_projection(plain.seat.id)
                .unwrap()
                .verbs
                .contains(&Verb::PromoteMain)
        );

        let without = |mut row: Session, store: &Store| {
            row.id = Uuid::new_v4();
            store.insert_session(&row).unwrap();
            row.id
        };
        let worker = without(pm.seat.clone(), &pm.store);
        assert_eq!(
            pm.store.promote_main_seat(worker).unwrap(),
            PromoteMainSeat::NotManager
        );
        let mut orphan = pm.seat.clone();
        orphan.project_id = None;
        let orphan = without(orphan, &pm.store);
        assert_eq!(
            pm.store.promote_main_seat(orphan).unwrap(),
            PromoteMainSeat::NotManager
        );

        pm.store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: project,
                expected_scope_version: 1,
                expected_policy_version: 1,
                idempotency_key: "seat-status".into(),
                policy: ManagerPolicyV2 {
                    mode: ManagerOperatingModeV2::Status,
                    capabilities: vec![Capability::WorkPlan, Capability::MainPromotion],
                    ..Default::default()
                },
            })
            .unwrap();
        assert_eq!(
            pm.store.promote_main_seat(pm.seat.id).unwrap(),
            PromoteMainSeat::NotExecuting
        );
    }
}
