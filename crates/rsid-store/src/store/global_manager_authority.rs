//! #1235 (fractal manager hierarchy S1, plan §2.3): a portfolio node's seat
//! holds the project-manager verb set inside every project of its grant.
//! Since #1236 (S2) the arm resolves through the caller's own node: several
//! disjoint nodes may be active, and each seat reaches only its coverage.
//!
//! The arm copies the area-node storage principal precedent
//! (`manager_node_authority.rs`): the V2 ledger principal of a node acting
//! in project `p` is `(p, seat root, authority epoch)`.
//! - The authority epoch is `manager_portfolio_nodes.authority_epoch`: the
//!   `grant_version` of the operator grant that opened it. It bumps on an
//!   operator edit and never on a #1005 context-cap seat transfer, so the
//!   successor controls its predecessor's workers; an operator re-grant or a
//!   revoke starts a new epoch.
//! - The seat root is that epoch grant's seat. Every context-cap successor
//!   continues from it, so this is the lineage root of the transfer chain,
//!   read from immutable grant history rather than a lineage walk.
//! - The fence is `{scope_version: epoch, policy_version: grant_version}`.
//!   Every effect re-resolves the arm, so a revoke, replacement or transfer
//!   between admission and effect refuses the effect.
//!
//! Identity always comes from the transport-bound caller; `project_id` is only
//! a target checked against the grant.

use std::collections::HashSet;

use rsi_common::global_manager::{GlobalManagerGrantV1, MANAGER_PROJECT_NOT_IN_SCOPE};
use rsi_common::grant_narrowing::{
    intersect_launches, launch_narrowing, portfolio_effective_launches,
};
use rsi_common::harness_manager::{HarnessManagerConfigV1, HarnessManagerScopeModeV1};
use rsi_common::harness_manager_v2::{
    HarnessManagerPolicyConfigV2, ManagerCapabilityV2, ManagerFenceV2, ManagerLaunchChoiceV2,
    ManagerOperatingModeV2, ManagerPolicyV2,
};
use rsi_common::satellite_launch_ceiling::SatelliteInheritanceV1;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::{ManagerAuthorityV2, Store, refused};
use crate::error::{DaemonError, Result};
use crate::store::portfolio_nodes::{
    PORTFOLIO_DEPTH_LIMIT, chain_seat_node_on, latest_node_grant_on, node_grant_on,
    portfolio_head_on, retired_chain_seat_on, seat_grant_on,
};
use crate::store::session_lineage::walk_continued_from_on;

/// Capabilities the global arm never exercises in S1: root succession belongs
/// to the project manager seat, and Git effects and delegated operator calls
/// stay with the project manager (and the operator) until a later slice
/// re-proves them for a portfolio principal.
const WITHHELD: &[ManagerCapabilityV2] = &[
    ManagerCapabilityV2::SelfSuccession,
    ManagerCapabilityV2::GitEffect,
    ManagerCapabilityV2::OperatorDelegation,
    ManagerCapabilityV2::StorageControl,
    ManagerCapabilityV2::DaemonSettings,
];

/// A portfolio node's active seat acting in one covered project.
#[derive(Debug, Clone)]
pub struct GlobalProjectPrincipal {
    /// The portfolio node the seat holds.
    pub node_id: Uuid,
    pub grant: GlobalManagerGrantV1,
    pub project_id: Uuid,
    /// V2 storage principal: the seat of the epoch's operator grant.
    pub seat_root: Uuid,
    pub authority_epoch: i64,
}

impl GlobalProjectPrincipal {
    /// The daemon's current fence for this principal.
    pub fn fence(&self) -> ManagerFenceV2 {
        ManagerFenceV2 {
            scope_version: self.authority_epoch,
            policy_version: self.grant.grant_version,
        }
    }

    /// Whether `config` is this principal's ledger config.
    pub fn owns_config(&self, config: &HarnessManagerConfigV1) -> bool {
        config.project_id == self.project_id
            && config.manager_session_id == self.seat_root
            && config.row_version == self.authority_epoch
    }
}

/// The portfolio arm for `caller` in `project`, read through `conn` (an open
/// transaction sees its own snapshot). The caller's node is the one whose
/// active grant names it as the seat (one active grant per seat).
/// - `Ok(None)`: the caller holds no portfolio seat.
/// - `manager_node_custody_changed`: the caller is a retired seat of an
///   active node's current transfer chain; its token never borrows the
///   successor's grant.
/// - `manager_project_not_in_scope`: the node's grant does not cover
///   `project`.
pub(crate) fn global_project_principal_on(
    conn: &Connection,
    caller: Uuid,
    project: Uuid,
) -> Result<Option<GlobalProjectPrincipal>> {
    let Some(record) = seat_grant_on(conn, caller)? else {
        if retired_chain_seat_on(conn, caller)? {
            return Err(refused("manager_node_custody_changed"));
        }
        return Ok(None);
    };
    let node_id = record
        .node_id
        .ok_or_else(|| DaemonError::Store("an active global manager grant has no node".into()))?;
    let (authority_epoch, seat_root, _) = portfolio_head_on(conn, node_id)?;
    if !record.grant.project_ids.contains(&project) {
        return Err(refused(MANAGER_PROJECT_NOT_IN_SCOPE));
    }
    Ok(Some(GlobalProjectPrincipal {
        node_id,
        grant: record.grant,
        project_id: project,
        seat_root,
        authority_epoch,
    }))
}

/// `Ok(None)` when the grant does not cover the project, so a caller's own
/// project keeps its legacy and area denial codes. Other refusals and Store
/// errors propagate.
pub(crate) fn uncovered_is_none<T>(result: Result<Option<T>>) -> Result<Option<T>> {
    match result {
        Err(DaemonError::InvalidParam(code)) if code == MANAGER_PROJECT_NOT_IN_SCOPE => Ok(None),
        other => other,
    }
}

/// The global arm of the guarded Issue authority: the active seat whose grant
/// covers `project` and whose project policy holds `IssueCoordinate`. A
/// mutation also needs an Execute, unpaused policy (a Status-mode global
/// reads only). Returns the authority epoch recorded as the actor's scope.
pub(crate) fn global_issue_authority_on(
    conn: &Connection,
    caller: Uuid,
    project: Uuid,
    mutation: bool,
) -> Result<Option<i64>> {
    let Some(principal) = global_project_principal_on(conn, caller, project)? else {
        return Ok(None);
    };
    let policy = &principal.grant.project_policy;
    if !policy
        .capabilities
        .contains(&ManagerCapabilityV2::IssueCoordinate)
        || (mutation && !policy_executes(policy))
    {
        return Err(refused("manager_v2_capability_denied"));
    }
    Ok(Some(principal.authority_epoch))
}

fn policy_executes(policy: &ManagerPolicyV2) -> bool {
    policy.mode == ManagerOperatingModeV2::Execute && !policy.paused
}

/// The launches the global may make in a project (#1237: shared with the
/// narrowing rule).
fn effective_launches(
    grant: &GlobalManagerGrantV1,
) -> Vec<rsi_common::harness_manager_v2::ManagerLaunchChoiceV2> {
    rsi_common::grant_narrowing::portfolio_effective_launches(
        &grant.allowed_launches,
        &grant.project_policy,
    )
}

impl Store {
    /// See [`global_project_principal_on`].
    pub(crate) fn global_project_principal(
        &self,
        caller: Uuid,
        project: Uuid,
    ) -> Result<Option<GlobalProjectPrincipal>> {
        global_project_principal_on(&self.conn, caller, project)
    }

    /// Live Epics of `project` under a live root Group, ordered by id (the
    /// order progress paging relies on).
    pub fn global_project_epics(&self, project: Uuid) -> Result<Vec<Uuid>> {
        let mut statement = self.conn.prepare(
            "SELECT e.id FROM sessions e JOIN sessions g ON g.id=e.parent_id
             WHERE e.project_id=?1 AND e.session_kind='Epic'
               AND e.status NOT IN ('Archived','Deleted') AND g.project_id=e.project_id
               AND g.session_kind='Group' AND g.parent_id IS NULL
               AND g.status NOT IN ('Archived','Deleted')
             ORDER BY e.id",
        )?;
        let ids = statement
            .query_map([project.to_string()], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.into_iter()
            .map(|id| {
                Uuid::parse_str(&id).map_err(|_| refused("manager_v2_invalid_stored_identity"))
            })
            .collect()
    }

    /// The synthetic project-scope authority of one global principal:
    /// project `p`, scope `Project`, every live Epic of `p`, the seat root as
    /// the storage principal and the epoch as the scope version.
    pub(crate) fn global_manager_authority_for(
        &self,
        principal: &GlobalProjectPrincipal,
        caller: Uuid,
    ) -> Result<ManagerAuthorityV2> {
        let epics = self.global_project_epics(principal.project_id)?;
        let mut policy = principal.grant.project_policy.clone();
        policy.allowed_launches = effective_launches(&principal.grant);
        Ok(ManagerAuthorityV2 {
            config: HarnessManagerConfigV1 {
                project_id: principal.project_id,
                manager_session_id: principal.seat_root,
                current_session_id: Some(caller),
                epic_ids: epics.clone(),
                scope_mode: HarnessManagerScopeModeV1::Project,
                selected_epic_ids: Some(epics),
                group_ids: Vec::new(),
                row_version: principal.authority_epoch,
                updated_at: principal.grant.updated_at,
            },
            grant: HarnessManagerPolicyConfigV2 {
                project_id: principal.project_id,
                manager_session_id: principal.seat_root,
                scope_version: principal.authority_epoch,
                row_version: principal.grant.grant_version,
                policy,
                updated_at: principal.grant.updated_at,
                revoked: false,
            },
            caller,
            is_manager: true,
        })
    }

    /// The current (unfenced) global authority of `caller` in `project`, or
    /// `None` when the caller is not the active global seat. Refuses
    /// `manager_project_not_in_scope` outside the grant.
    pub(crate) fn global_manager_authority_current(
        &self,
        caller: Uuid,
        project: Uuid,
    ) -> Result<Option<ManagerAuthorityV2>> {
        self.global_project_principal(caller, project)?
            .map(|principal| self.global_manager_authority_for(&principal, caller))
            .transpose()
    }

    /// The fenced global arm used by admission and by every effect-time
    /// recheck. A fence from another epoch or grant version refuses
    /// `manager_node_authority_changed`.
    pub(crate) fn global_manager_authorize(
        &self,
        caller: Uuid,
        project: Uuid,
        fence: &ManagerFenceV2,
        capability: Option<ManagerCapabilityV2>,
    ) -> Result<Option<ManagerAuthorityV2>> {
        let Some(principal) = self.global_project_principal(caller, project)? else {
            return Ok(None);
        };
        let current = principal.fence();
        if fence.scope_version != current.scope_version
            || fence.policy_version != current.policy_version
        {
            return Err(refused("manager_node_authority_changed"));
        }
        if let Some(required) = capability
            && (WITHHELD.contains(&required)
                || !principal
                    .grant
                    .project_policy
                    .capabilities
                    .contains(&required))
        {
            return Err(refused("manager_v2_capability_denied"));
        }
        self.global_manager_authority_for(&principal, caller)
            .map(Some)
    }

    /// The global authority whose ledger config is exactly `config`, if any.
    /// Used where a config is re-resolved without its caller's request
    /// (policy, direct Epics, mail route).
    pub(crate) fn global_authority_for_config(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<Option<ManagerAuthorityV2>> {
        let Some(caller) = config.current_session_id else {
            return Ok(None);
        };
        // A retired seat or an uncovered project simply is not this config.
        let principal = match self.global_project_principal(caller, config.project_id) {
            Ok(principal) => principal,
            Err(DaemonError::InvalidParam(_)) => None,
            Err(error) => return Err(error),
        };
        principal
            .filter(|principal| principal.owns_config(config))
            .map(|principal| self.global_manager_authority_for(&principal, caller))
            .transpose()
    }

    /// #1237: every active node covering `project`, root first: one line of
    /// authority (sibling coverage is disjoint at every depth).
    pub fn portfolio_chain_heads(&self, project: Uuid) -> Result<Vec<PortfolioHead>> {
        let mut heads = Vec::new();
        for coverage in self.portfolio_chain_for_project(project)? {
            let Some(record) = node_grant_on(&self.conn, coverage.node_id)? else {
                continue;
            };
            let (epoch, seat_root, started) = portfolio_head_on(&self.conn, coverage.node_id)?;
            heads.push(PortfolioHead {
                node_id: coverage.node_id,
                epoch,
                seat_root,
                started,
                record,
            });
        }
        Ok(heads)
    }

    /// #1641 S3a: the session of `project`'s manager seat when that manager
    /// can act now (unrevoked config and grant, a seat session that is not
    /// archived or deleted). `None` when the project has no live manager.
    pub fn on_call_project_manager_seat(&self, project: Uuid) -> Result<Option<Uuid>> {
        let Some(config) = self.get_harness_manager(project)? else {
            return Ok(None);
        };
        if config.is_revoked()
            || !self.manager_v2_ledger_live(
                project,
                config.manager_session_id,
                config.row_version,
            )?
        {
            return Ok(None);
        }
        Ok(config.current_session_id)
    }

    /// #1641 S3a: the active portfolio nodes covering `project` whose seat
    /// session is live, nearest (deepest) first, as `(node_id, seat_session)`.
    pub fn on_call_portfolio_seats(&self, project: Uuid) -> Result<Vec<(Uuid, Uuid)>> {
        let mut seats = Vec::new();
        for head in self.portfolio_chain_heads(project)?.into_iter().rev() {
            let live = self.get_session(head.seat_root)?.is_some_and(|session| {
                !matches!(
                    session.status,
                    rsi_common::types::SessionStatus::Archived
                        | rsi_common::types::SessionStatus::Deleted
                )
            });
            if live {
                seats.push((head.node_id, head.seat_root));
            }
        }
        Ok(seats)
    }

    /// The index in `chain` of the node whose ledger principal `config` is.
    fn chain_position(chain: &[PortfolioHead], config: &HarnessManagerConfigV1) -> Option<usize> {
        chain.iter().position(|head| {
            config.manager_session_id == head.seat_root && config.row_version == head.epoch
        })
    }

    /// The nodes above the principal of `config` in its project's chain: the
    /// whole chain for a project or area principal, the strict ancestors for
    /// a portfolio principal.
    pub(crate) fn portfolio_ancestors_of(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<(Vec<PortfolioHead>, Option<PortfolioHead>)> {
        let mut chain = self.portfolio_chain_heads(config.project_id)?;
        match Self::chain_position(&chain, config) {
            Some(position) => {
                let own = chain.swap_remove(position);
                chain.truncate(position);
                Ok((chain, Some(own)))
            }
            None => Ok((chain, None)),
        }
    }

    /// Resolve a principal's launch list against every live ancestor grant.
    /// An empty own list inherits a finite ancestor list. With no ancestor
    /// and no own list, a seat on a paired satellite inherits that host's
    /// own providers (#7605, `HOST_LAUNCH_PROVIDERS_KEY`); anywhere
    /// else the result stays empty: launch admission, topology and automatic
    /// recovery fail closed.
    pub fn manager_effective_launches(
        &self,
        config: &HarnessManagerConfigV1,
        own: &[ManagerLaunchChoiceV2],
    ) -> Result<Vec<ManagerLaunchChoiceV2>> {
        let mut launches = self.manager_exact_effective_launches(config, own)?;
        // #3417: the project's active provider grants add their any-model
        // entries, narrowed by every ancestor like an own list. A spent or
        // expired grant adds nothing, and an exact tuple is untouched.
        let granted = self.project_provider_grant_launches(config.project_id)?;
        if !granted.is_empty() {
            for choice in self.manager_exact_effective_launches(config, &granted)? {
                if !launches.contains(&choice) {
                    launches.push(choice);
                }
            }
        }
        let off = self.providers_switched_off()?;
        launches.retain(|choice| !off.contains(&choice.provider));
        Ok(launches)
    }

    pub(crate) fn manager_exact_effective_launches(
        &self,
        config: &HarnessManagerConfigV1,
        own: &[ManagerLaunchChoiceV2],
    ) -> Result<Vec<ManagerLaunchChoiceV2>> {
        let (ancestors, _) = self.portfolio_ancestors_of(config)?;
        // #7605: an empty list is no restriction of its own. With no grant
        // above it a satellite seat inherits what its host can launch; an
        // explicit list, or any ancestor, is resolved exactly as before.
        // #7659: inside the operator's ceiling where a hub pushed the policy.
        if own.is_empty() && ancestors.is_empty() {
            let host = self.satellite_seat_inherits_host(config)?;
            return Ok(SatelliteInheritanceV1::launches_of(host));
        }
        let mut launches = (!own.is_empty()).then(|| own.to_vec());
        for head in &ancestors {
            let grant = &head.record.grant;
            let effective =
                portfolio_effective_launches(&grant.allowed_launches, &grant.project_policy);
            launches = Some(match launches {
                Some(current) => intersect_launches(&current, &effective),
                None => effective,
            });
        }
        Ok(launches.unwrap_or_default())
    }

    /// #4353: the effort ceiling of a principal's model-only launch entries:
    /// the lowest "Max effort" override on its own policy and every live
    /// ancestor grant's policy, else the live `orchestration_max_child_effort`
    /// setting (read at each launch, so a Settings change applies to every
    /// inheriting grant at once). `None`: no ceiling.
    pub fn manager_launch_effort_ceiling(
        &self,
        config: &HarnessManagerConfigV1,
        own_launches: &[ManagerLaunchChoiceV2],
        own_max_effort: Option<&str>,
    ) -> Result<LaunchEffortCeiling> {
        let (ancestors, own) = self.portfolio_ancestors_of(config)?;
        let mut explicit = own_max_effort.map(str::to_string);
        for head in &ancestors {
            let ancestor = head.record.grant.project_policy.max_effort.as_deref();
            explicit =
                rsi_common::model_control::lower_effort_ceiling(explicit.as_deref(), ancestor)
                    .map(str::to_string);
        }
        let mut ceiling = LaunchEffortCeiling::resolve(&self.conn, explicit)?;
        if !own_launches.is_empty() {
            let mut own_choices = own_launches.to_vec();
            own_choices.extend(self.project_provider_grant_launches(config.project_id)?);
            ceiling.grants.push(own_choices);
        }
        for head in ancestors.iter().chain(own.iter()) {
            ceiling.retain_grant(&head.record.grant);
        }
        Ok(ceiling)
    }

    /// #4509: `launch` with an omitted effort pinned under the principal's
    /// ceiling ([`Self::manager_launch_effort_ceiling`],
    /// [`LaunchEffortCeiling::pin`]). Every manager launch path that may omit
    /// an effort pins it with this before its gate and launches the result;
    /// a path that does not is refused by the gate instead.
    pub fn manager_pinned_launch(
        &self,
        config: &HarnessManagerConfigV1,
        own_max_effort: Option<&str>,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<ManagerLaunchChoiceV2> {
        if launch.effort.is_some() {
            return Ok(launch.clone());
        }
        Ok(self
            .manager_launch_effort_ceiling(config, &[], own_max_effort)?
            .pin(launch))
    }

    /// #4456: the ceiling of a grant with no manager appointment to resolve
    /// an ancestor chain from: its own "Max effort", else the live setting.
    pub fn own_launch_effort_ceiling(
        &self,
        own_max_effort: Option<&str>,
    ) -> Result<LaunchEffortCeiling> {
        LaunchEffortCeiling::resolve(&self.conn, own_max_effort.map(str::to_string))
    }

    /// #4353: refuse a launch whose effort is above the ceiling of the
    /// model-only entries that list its model (`allowed` already admits its
    /// provider and model). A legacy entry pinning the requested effort still
    /// admits it.
    pub(crate) fn manager_launch_ceiling_gate(
        &self,
        config: &HarnessManagerConfigV1,
        own_launches: &[ManagerLaunchChoiceV2],
        own_max_effort: Option<&str>,
        allowed: &[ManagerLaunchChoiceV2],
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<()> {
        let ceiling = self.manager_launch_effort_ceiling(config, own_launches, own_max_effort)?;
        if ceiling.admitted_by(allowed, launch) {
            return Ok(());
        }
        Err(refused(&ceiling.refusal(launch)))
    }

    /// Admission and inspection use the same live intersection. An empty
    /// resolved list never grants a launch, including an independent PM.
    /// #4353: a model-only entry admits efforts up to the principal's ceiling
    /// (`own_max_effort` is its own policy's "Max effort").
    pub(crate) fn manager_launch_policy_gate(
        &self,
        config: &HarnessManagerConfigV1,
        own: &[ManagerLaunchChoiceV2],
        own_max_effort: Option<&str>,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<()> {
        let allowed = self.manager_effective_launches(config, own)?;
        if !allowed.iter().any(|choice| choice.allows(launch)) {
            let ancestors = self.portfolio_ancestors_of(config)?.0;
            let off = if self.providers_switched_off()?.contains(&launch.provider) {
                format!(
                    "; {}",
                    rsi_common::provider_launch_switch::refusal(launch.provider)
                )
            } else {
                String::new()
            };
            let hint =
                if let Some(grant) = self.provider_grant_refusal_hint(config.project_id, launch) {
                    // #3417: the provider grant that did not admit it names itself,
                    // its spend and the screen that raises it.
                    format!("; {grant}")
                } else if ancestors.is_empty() && (allowed.is_empty() || own.is_empty()) {
                    // #1941: name the fix; the stable code prefix stays first.
                    // #7605: a satellite seat inherits its host, so there
                    // the fix is a usable provider on the satellite.
                    // #7659: or the hub bound that kept this launch out.
                    let host = self.satellite_seat_inherits_host(config)?;
                    SatelliteInheritanceV1::refusal_hint(host.as_ref(), allowed.is_empty())
                } else {
                    String::new()
                };
            // #1047: when the ancestor walk narrowed the saved list, say which
            // ancestor dropped an entry and how many were saved, so an emptied
            // list is visible without reading the ledger. Additive: the code
            // prefix, the resolved list and every #3417/#1941 hint stay as they
            // were, and a launch nothing dropped reports nothing.
            // #7302: the report also names the rule that set the narrowing
            // node's bound (an empty project_policy list is no narrowing: the
            // bound is the grant's own list), so a saved list emptied by a
            // grant that lacks its entries is not mistaken for deny-all.
            let labels: Vec<String> = ancestors
                .iter()
                .map(|head| head.node_id.to_string())
                .collect();
            let narrowing = launch_narrowing(
                own,
                ancestors.iter().zip(&labels).map(|(head, label)| {
                    (
                        label.as_str(),
                        head.record.grant.allowed_launches.as_slice(),
                        &head.record.grant.project_policy,
                    )
                }),
            )
            .map(|report| format!("; {}", report.message()))
            .unwrap_or_default();
            let layer = self.missing_launch_layer_clause(config, own, &ancestors, launch)?;
            return Err(refused(&format!(
                "manager_v2_launch_not_granted: allowed_launches={}{off}{hint}{narrowing}{layer}",
                serde_json::to_string(&allowed)?
            )));
        }
        self.manager_launch_ceiling_gate(config, own, own_max_effort, &allowed, launch)?;
        self.manager_ancestor_launch_gate(config, own_max_effort, launch)
    }

    /// #7250: the refusal clause naming the first grant layer, root first
    /// then the PM grant, that lacks `launch` (empty when no layer grants
    /// anything). Message only: admission is decided by the caller.
    fn missing_launch_layer_clause(
        &self,
        config: &HarnessManagerConfigV1,
        own: &[ManagerLaunchChoiceV2],
        ancestors: &[PortfolioHead],
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<String> {
        let mut tiers = Vec::with_capacity(ancestors.len());
        for head in ancestors {
            tiers.push((
                head.node_id.to_string(),
                // Display only (refusal text); authority never reads it.
                crate::store::portfolio_nodes::node_display_label_on(&self.conn, head.node_id)?,
            ));
        }
        // The PM layer is its own saved list plus the project's provider
        // grants (#3417); an empty saved list inherits and lacks nothing.
        let mut pm = own.to_vec();
        if !pm.is_empty() {
            pm.extend(self.project_provider_grant_launches(config.project_id)?);
        }
        let layers = ancestors.iter().zip(&tiers).map(|(head, (node, tier))| {
            rsi_common::grant_layers::AncestorGrantLayerV1 {
                node,
                tier,
                allowed_launches: &head.record.grant.allowed_launches,
                policy: &head.record.grant.project_policy,
            }
        });
        Ok(
            rsi_common::grant_layers::first_layer_missing_launch(launch, layers, &pm)
                .map(|missing| format!("; {}", missing.message(launch)))
                .unwrap_or_default(),
        )
    }

    /// #1412: the launches a principal may make are the intersection of its
    /// own policy list (checked by the caller) and, live, every ancestor
    /// node's effective launches: the grant's `allowed_launches` narrowed by
    /// its project policy. An appointed PM's policy keeps no copy of the
    /// grant's list, so a grant widened (or narrowed) after the appointment
    /// applies to the PM at its next launch.
    pub(crate) fn manager_ancestor_launch_gate(
        &self,
        config: &HarnessManagerConfigV1,
        own_max_effort: Option<&str>,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<()> {
        let (ancestors, _) = self.portfolio_ancestors_of(config)?;
        // A delegated empty list means inherit, even after the operator
        // removes its last ancestor. It must not turn into an unrestricted
        // root policy. This ancestry-only check is also used by storage
        // diagnostics; production admission first checks the resolved policy
        // in manager_launch_policy_gate, including independent PMs.
        if ancestors.is_empty() && self.delegated_inheriting_seat(config)? {
            return Err(refused("manager_v2_launch_not_granted"));
        }
        let ceiling = self.manager_launch_effort_ceiling(config, &[], own_max_effort)?;
        for head in &ancestors {
            let grant = &head.record.grant;
            let granted =
                portfolio_effective_launches(&grant.allowed_launches, &grant.project_policy)
                    .iter()
                    .any(|choice| choice.admits(launch, ceiling.effort.as_deref()));
            if !granted {
                return Err(refused("manager_v2_launch_not_granted"));
            }
            if !grant
                .allowed_launches
                .iter()
                .any(|choice| choice.admits(launch, ceiling.effort.as_deref()))
            {
                return Err(refused(&ceiling.refusal(launch)));
            }
        }
        Ok(())
    }

    /// #7301: the live launch authority of the portfolio principal a launch
    /// in `project` recorded as its V2 ledger principal (`principal`, the
    /// seat root, at `scope_version`, its authority epoch). The principal
    /// resolves to the node it acts for and then to that node's current head
    /// in the project's chain, so a later grant edit applies and nothing is
    /// wider than the live grant. Returns the node's ledger config, its own
    /// effective launches (the grant's list narrowed by its project policy,
    /// exactly what [`Self::global_manager_authority_for`] admits a launch
    /// against) and its "Max effort". `None` when the principal is no
    /// portfolio seat (a project manager, area node or Epic lead). A node
    /// whose grant was revoked or no longer covers the project is refused
    /// with an empty effective list (#7372): revocation is never laxer than
    /// narrowing, so its leaves never fall back to the project gate.
    pub(crate) fn portfolio_launch_authority(
        &self,
        project: Uuid,
        principal: Uuid,
        scope_version: i64,
    ) -> Result<
        Option<(
            HarnessManagerConfigV1,
            Vec<ManagerLaunchChoiceV2>,
            Option<String>,
        )>,
    > {
        let Some(node) = self.portfolio_origin_node(&principal.to_string(), scope_version)? else {
            return Ok(None);
        };
        let Some(head) = self
            .portfolio_chain_heads(project)?
            .into_iter()
            .find(|head| head.node_id == node)
        else {
            return Err(refused(&format!(
                "manager_v2_launch_not_granted: allowed_launches=[]; the admitting portfolio node {node} no longer grants project {project}"
            )));
        };
        let grant = &head.record.grant;
        let config = HarnessManagerConfigV1 {
            project_id: project,
            manager_session_id: head.seat_root,
            current_session_id: None,
            epic_ids: Vec::new(),
            scope_mode: HarnessManagerScopeModeV1::Project,
            selected_epic_ids: None,
            group_ids: Vec::new(),
            row_version: head.epoch,
            updated_at: grant.updated_at,
        };
        Ok(Some((
            config,
            effective_launches(grant),
            grant.project_policy.max_effort.clone(),
        )))
    }

    /// #1301: the portfolio node a V2 ledger principal acts for, if any.
    /// `session` is the principal's seat root (a lifecycle operation) or the
    /// requesting seat (a topology execution, possibly a context-cap
    /// successor); `version` is its scope version, a node's authority epoch:
    /// the `grant_version` of the grant that opened it. The principal is that
    /// grant's node when `session` seats a grant of the same node at or after
    /// the epoch. A pre-M1 epoch grant carries no node id (only the
    /// backfilled root's chain reaches that far back) and, like a project
    /// manager, area node or Epic lead, resolves to `None`.
    pub(crate) fn portfolio_origin_node(
        &self,
        session: &str,
        version: i64,
    ) -> Result<Option<Uuid>> {
        let node: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT g0.node_id FROM global_manager_grants g0 WHERE g0.grant_version=?2
                   AND EXISTS(SELECT 1 FROM global_manager_grants g WHERE g.seat_session_id=?1
                     AND g.grant_version>=g0.grant_version AND g.node_id IS g0.node_id)",
                params![session, version],
                |row| row.get(0),
            )
            .optional()?;
        node.flatten()
            .map(|id| {
                Uuid::parse_str(&id).map_err(|_| DaemonError::Store("invalid node id".into()))
            })
            .transpose()
    }

    /// #1301: `node` and the nodes above it, by each one's newest grant
    /// (active, else its last revoked one), so a revoked origin is still
    /// charged to the ancestors it had, never to a node that was below it.
    pub(crate) fn portfolio_lineage(&self, node: Uuid) -> Result<Vec<Uuid>> {
        let mut lineage = vec![node];
        let mut cursor = latest_node_grant_on(&self.conn, node)?.and_then(|r| r.parent_node_id);
        while let Some(parent) = cursor {
            if lineage.contains(&parent) || lineage.len() > PORTFOLIO_DEPTH_LIMIT {
                return Err(DaemonError::Store(
                    "portfolio parent chain is too deep or cyclic".into(),
                ));
            }
            lineage.push(parent);
            cursor = latest_node_grant_on(&self.conn, parent)?.and_then(|r| r.parent_node_id);
        }
        Ok(lineage)
    }

    /// Whether `anchor` is the storage principal (seat root) of any node in
    /// `project`'s chain (#1237: any depth).
    pub(crate) fn is_global_principal_anchor(&self, project: Uuid, anchor: Uuid) -> Result<bool> {
        Ok(self
            .portfolio_chain_heads(project)?
            .iter()
            .any(|head| head.seat_root == anchor))
    }

    /// #1235 rule (c), mutations flow down: `target` is owned by a principal
    /// `acting` may not mutate when it (or a parent below its Epic, or a
    /// rotation predecessor) is a seat of another active node's transfer
    /// chain, or was created by the ledger of a node above `acting` in the
    /// project's chain. #1236: the target's portfolio identity is resolved
    /// before the acting principal's, so a node never mutates the seat of a
    /// disjoint node hosted in its project. #1237: at any depth; a node is
    /// exempt only for its own seats and the sessions its own ledger or a
    /// descendant's created, never for an ancestor's or a sibling's.
    pub(crate) fn manager_target_owned_by_ancestor(
        &self,
        acting: &HarnessManagerConfigV1,
        target: Uuid,
    ) -> Result<bool> {
        let (ancestors, own) = self.portfolio_ancestors_of(acting)?;
        let acting_node = own.as_ref().map(|head| head.node_id);
        let ancestor_roots: Vec<String> = ancestors
            .iter()
            .map(|head| head.seat_root.to_string())
            .collect();
        let ancestor_roots = serde_json::to_string(&ancestor_roots)?;
        // #6514: neither walk has a hop bound. A seat rotates as often as it
        // needs to, and a bound here answered "not owned" for a rotation
        // predecessor past it, which widened what `acting` may mutate. A
        // cycle on either chain is corrupt data and fails the check closed:
        // `continued_from_cycle` on the rotation chain, `parent_cycle` on the
        // parent chain.
        let mut parents = HashSet::new();
        let mut cursor = Some(target);
        while let Some(id) = cursor {
            if !parents.insert(id) {
                return Err(DaemonError::Store(format!(
                    "parent_cycle: the ownership walk revisits {id}"
                )));
            }
            let owned = walk_continued_from_on(&self.conn, id, |member| {
                let created: bool = !ancestors.is_empty()
                    && self.conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM harness_manager_v2_operations
                           WHERE project_id=?2 AND manager_session_id IN (SELECT value FROM json_each(?3))
                             AND kind='lifecycle_action' AND target_session_id=?1
                             AND json_extract(payload_json,'$.request.operation.action')='create_session')",
                        params![member.to_string(), acting.project_id.to_string(), ancestor_roots],
                        |row| row.get(0),
                    )?;
                let owned = created
                    || chain_seat_node_on(&self.conn, member)?
                        .is_some_and(|node| Some(node) != acting_node);
                Ok(owned.then_some(()))
            })?;
            if owned.is_some() {
                return Ok(true);
            }
            let Some(row) = self.get_session(id)? else {
                break;
            };
            if !rsi_common::is_leaf_kind(row.session_kind) {
                break;
            }
            cursor = row.parent_id;
        }
        Ok(false)
    }
}

/// One active node of a project's chain (#1237).
#[derive(Debug, Clone)]
pub struct PortfolioHead {
    pub node_id: Uuid,
    pub epoch: i64,
    /// The V2 storage principal of the node in every covered project.
    pub seat_root: Uuid,
    /// `created_at` of the epoch's operator grant: budget counts start here.
    pub started: String,
    pub record: crate::store::portfolio_nodes::GrantRecord,
}

/// The manager principal one call resolves to: plan §2.3's arms in order.
#[derive(Debug, Clone)]
pub enum ManagerCallerV1 {
    /// The legacy appointment (`manager_config_for_caller`): the project's
    /// current manager (`is_manager`) or a managed Epic lead. Unchanged.
    Legacy {
        config: HarnessManagerConfigV1,
        is_manager: bool,
    },
    /// An area node (`authorize_area_node`). Unchanged.
    Area(ManagerAuthorityV2),
    /// The active global seat inside its grant (#1235).
    Global(ManagerAuthorityV2),
}

impl Store {
    /// `project` when it names a project other than the caller's own; only
    /// the global arm can serve such a target.
    fn manager_foreign_target(&self, caller: Uuid, project: Option<Uuid>) -> Result<Option<Uuid>> {
        let Some(project) = project else {
            return Ok(None);
        };
        let own = self
            .get_session(caller)?
            .and_then(|session| session.project_id);
        Ok((own != Some(project)).then_some(project))
    }

    /// Resolve the current (unfenced) principal of `caller` for a
    /// project-bound read or admission. `project: None` (or the caller's own
    /// project) keeps the legacy then area order, then tries the global arm
    /// for the caller's own project. Another project is served only by the
    /// global arm and is otherwise refused `manager_project_not_in_scope`.
    pub fn resolve_manager_caller(
        &self,
        caller: Uuid,
        project: Option<Uuid>,
    ) -> Result<ManagerCallerV1> {
        if let Some(project) = self.manager_foreign_target(caller, project)? {
            return self
                .global_manager_authority_current(caller, project)?
                .map(ManagerCallerV1::Global)
                .ok_or_else(|| refused(MANAGER_PROJECT_NOT_IN_SCOPE));
        }
        match self.manager_config_for_caller(caller) {
            Ok((config, is_manager)) => Ok(ManagerCallerV1::Legacy { config, is_manager }),
            Err(denial) => {
                if let Some(authority) = self.manager_area_authority_current(caller)? {
                    return Ok(ManagerCallerV1::Area(authority));
                }
                let own = self
                    .get_session(caller)?
                    .and_then(|session| session.project_id);
                if let Some(own) = own
                    && let Some(authority) =
                        uncovered_is_none(self.global_manager_authority_current(caller, own))?
                {
                    return Ok(ManagerCallerV1::Global(authority));
                }
                Err(denial)
            }
        }
    }

    /// [`Store::manager_v2_authorize`] with an optional target project: the
    /// legacy and area arms for the caller's own project, then the global arm.
    pub fn manager_v2_authorize_in(
        &self,
        caller: Uuid,
        project: Option<Uuid>,
        fence: &ManagerFenceV2,
        capability: Option<ManagerCapabilityV2>,
    ) -> Result<ManagerAuthorityV2> {
        fence.validate().map_err(refused)?;
        if let Some(project) = self.manager_foreign_target(caller, project)? {
            return self
                .global_manager_authorize(caller, project, fence, capability)?
                .ok_or_else(|| refused(MANAGER_PROJECT_NOT_IN_SCOPE));
        }
        match self.manager_v2_authorize_own(caller, fence, capability) {
            Ok(authority) => Ok(authority),
            Err(denial) => {
                let own = self
                    .get_session(caller)?
                    .and_then(|session| session.project_id);
                let Some(own) = own else {
                    return Err(denial);
                };
                uncovered_is_none(self.global_manager_authorize(caller, own, fence, capability))?
                    .ok_or(denial)
            }
        }
    }
}

/// #4353: where a launch's effort ceiling comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchEffortCeilingSource {
    /// A "Max effort" override on the grant chain.
    GrantOverride,
    /// The live `orchestration_max_child_effort` setting (every grant
    /// inherits it).
    Setting,
}

/// #4353: the effort ceiling a principal's model-only launch entries carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchEffortCeiling {
    /// `None`: no ceiling (the setting is unset and no grant overrides it).
    pub effort: Option<String>,
    pub source: LaunchEffortCeilingSource,
    /// Original grant lists, before intersection can turn a model-only
    /// ancestor entry into a descendant's exact effort pin (#4510).
    grants: Vec<Vec<ManagerLaunchChoiceV2>>,
}

impl LaunchEffortCeiling {
    /// The lowest explicit "Max effort" override found on a grant chain, else
    /// the live `orchestration_max_child_effort` setting (read now, so a
    /// Settings change reaches every inheriting grant at once).
    pub(crate) fn resolve(conn: &rusqlite::Connection, explicit: Option<String>) -> Result<Self> {
        Ok(match explicit {
            Some(effort) => Self {
                effort: Some(effort),
                source: LaunchEffortCeilingSource::GrantOverride,
                grants: Vec::new(),
            },
            None => Self {
                effort: crate::store::model_control::operator_launch_effort_setting(conn)?,
                source: LaunchEffortCeilingSource::Setting,
                grants: Vec::new(),
            },
        })
    }

    pub(crate) fn retain_grant(&mut self, grant: &GlobalManagerGrantV1) {
        self.grants.push(grant.allowed_launches.clone());
    }

    /// Whether `allowed` and every original grant independently admit
    /// `launch` under this ceiling ([`ManagerLaunchChoiceV2::admits`]). A pin
    /// produced by intersection exempts none of its model-only source grants.
    #[must_use]
    pub fn admitted_by(
        &self,
        allowed: &[ManagerLaunchChoiceV2],
        launch: &ManagerLaunchChoiceV2,
    ) -> bool {
        allowed
            .iter()
            .any(|choice| choice.admits(launch, self.effort.as_deref()))
            && self.grants.iter().all(|grant| {
                grant
                    .iter()
                    .any(|choice| choice.admits(launch, self.effort.as_deref()))
            })
    }

    /// The ceiling's source, as a refusal names it.
    #[must_use]
    pub fn source_label(&self) -> &'static str {
        match self.source {
            LaunchEffortCeilingSource::GrantOverride => "grant Max effort override",
            LaunchEffortCeilingSource::Setting => "setting orchestration_max_child_effort",
        }
    }

    /// #4509: `launch` with an omitted effort pinned under this ceiling
    /// ([`ManagerLaunchChoiceV2::pinned_under`]). A launch path stores and
    /// launches the result, so the provider launch names the effort the
    /// ceiling admitted and no provider default or operator configuration can
    /// raise it.
    #[must_use]
    pub fn pin(&self, launch: &ManagerLaunchChoiceV2) -> ManagerLaunchChoiceV2 {
        launch.pinned_under(self.effort.as_deref())
    }

    /// The stable code [`Self::refusal`] leads with: #4509's
    /// `manager_v2_launch_effort_unpinnable` when RSI cannot pin an effort on
    /// the launch's provider and model, else the above-ceiling code.
    #[must_use]
    pub fn refusal_code(&self, launch: &ManagerLaunchChoiceV2) -> &'static str {
        let live = rsi_common::model_utils::live_effort_ladder(launch.provider, &launch.model);
        match rsi_common::model_control::effort_pin_support(
            launch.provider,
            &launch.model,
            live.as_deref(),
        ) {
            rsi_common::model_control::EffortPinSupport::Unpinnable => {
                rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_UNPINNABLE
            }
            _ => rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_ABOVE_CEILING,
        }
    }

    /// The refusal for `launch` above this ceiling; the stable code first.
    /// #4456: an omitted effort is named by what it would run at. #4509: a
    /// launch RSI cannot pin an effort on says so and names the remedies.
    #[must_use]
    pub fn refusal(&self, launch: &ManagerLaunchChoiceV2) -> String {
        let code = self.refusal_code(launch);
        let ceiling = self.effort.as_deref().unwrap_or("none");
        if code == rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_UNPINNABLE {
            // #4564: an allowlist entry that names the effort does not help:
            // the provider would still not receive it.
            return format!(
                "{code}: RSI cannot pin an effort on {:?} {}, so it cannot hold the launch to the ceiling {ceiling} ({}), not even through an allowlist entry that names an effort; launch a provider and model RSI can pin, or raise the ceiling to {}",
                launch.provider,
                launch.model,
                self.source_label(),
                rsi_common::model_control::EFFORT_CEILING_TOP,
            );
        }
        let omitted = if launch.effort.is_none() {
            "; RSI pins an omitted effort on a fresh launch, and a resumed session keeps the effort it was launched with: relaunch it"
        } else {
            ""
        };
        format!(
            "{code}: {:?} {} at effort {} is above the ceiling {ceiling} ({}){omitted}; launch at an explicit effort of {} or lower, or raise the ceiling",
            launch.provider,
            launch.model,
            rsi_common::model_control::ceiling_effort_label(
                launch.provider,
                &launch.model,
                launch.effort.as_deref(),
            ),
            self.source_label(),
            self.effort.as_deref().unwrap_or("any effort"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::SessionProvider;

    fn launch(model: &str) -> ManagerLaunchChoiceV2 {
        ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: model.into(),
            effort: Some("high".into()),
        }
    }

    /// #1047: a refusal with no ancestor grant above the principal has nothing
    /// to name, so it keeps the exact text it had before the narrowing report.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_launch_refusal_without_a_narrowing_ancestor_names_none() {
        let store = Store::open_in_memory().unwrap();
        let config = HarnessManagerConfigV1 {
            project_id: Uuid::new_v4(),
            manager_session_id: Uuid::new_v4(),
            current_session_id: None,
            epic_ids: Vec::new(),
            scope_mode: HarnessManagerScopeModeV1::Project,
            selected_epic_ids: None,
            group_ids: Vec::new(),
            row_version: 1,
            updated_at: chrono::Utc::now(),
        };
        let own = vec![launch("a")];
        let message = store
            .manager_launch_policy_gate(&config, &own, None, &launch("b"))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(&format!(
                "manager_v2_launch_not_granted: allowed_launches={}",
                serde_json::to_string(&own).unwrap()
            )),
            "{message}"
        );
        assert!(!message.contains("narrowed by ancestor"), "{message}");
    }
}
