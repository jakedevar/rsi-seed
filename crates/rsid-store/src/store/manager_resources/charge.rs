//! #1309, plan §2.3(d): live caps are charged by origin. A live session and
//! its spend count only against the node that originated it and that node's
//! ancestors, never against a descendant, as #1301 charges creation budgets.
//!
//! A session's origin is the ledger that created it: a lifecycle creation
//! (`create_session`, `replace_lead`, `retry_lead`, `succeed_manager`) or a
//! launch-origin reservation by a portfolio principal, a manager-requested
//! topology attempt, or a delegated appointment's grantor (#1314). Rotation
//! successors and the children a leaf spawns inherit it. Work no portfolio
//! node originated (a project manager's, an operator's) is charged to every
//! node covering the project, as before.

use super::*;
use crate::store::harness_manager_v2::PortfolioHead;

/// Whose caps one policy check charges.
pub(crate) struct ChargeScope {
    /// Portfolio nodes whose origin is not charged here: every node whose
    /// lineage excludes this principal. Empty when no node exists, which
    /// keeps the unattributed accounting byte for byte.
    pub(crate) foreign: Vec<Uuid>,
    /// The ledgers of the chain nodes below this node in the project: what
    /// they originate (an appointed seat, #1314) counts here too.
    pub(crate) below: Vec<HarnessManagerConfigV1>,
}

/// One policy's usage under a [`ChargeScope`].
pub(super) struct ChargedUsage {
    pub active: u64,
    pub provider_active: u64,
    /// The ledgers counted (`config`'s own first), whose spend
    /// [`Store::manager_v2_charged_spend`] reads on demand (#6581).
    pub ledgers: Vec<(Uuid, i64)>,
    /// #235: the sessions `active` counts (the replaced slot left out) and
    /// the live sessions of the principal's own seat lineage it does not.
    pub counted: Vec<Uuid>,
    pub seat_active: Vec<Uuid>,
    /// The caller (`existing_session`) is of the principal's own seat lineage.
    pub existing_holds_seat: bool,
}

/// The live members one [`ChargeScope`] pays for. Their spend is
/// [`Store::manager_v2_charged_spend`] over `ledgers` (#6581).
pub(super) struct ChargedMembers {
    /// The live members, split into what the cap counts and the principal's
    /// own manager-seat sessions (#235).
    pub split: super::seat::SeatSplit,
    /// The ledgers counted: `config`'s own first, then those below it.
    pub ledgers: Vec<(Uuid, i64)>,
}

impl ChargedMembers {
    /// Every live member, counted or not.
    pub(super) fn live(&self) -> usize {
        self.split.counted.len() + self.split.seat_active.len()
    }
}

/// SQL: whether the V2 ledger principal (`manager`, `version`) acts for a
/// node of the JSON array `nodes` ([`Store::portfolio_origin_node`]).
fn foreign_principal(manager: &str, version: &str, nodes: &str) -> String {
    format!(
        // sql-dynamic-ok: column names and placeholders from this module
        "EXISTS(SELECT 1 FROM global_manager_grants g0 WHERE g0.grant_version={version}
           AND g0.node_id IN (SELECT value FROM json_each({nodes}))
           AND EXISTS(SELECT 1 FROM global_manager_grants g WHERE g.seat_session_id={manager}
             AND g.grant_version>=g0.grant_version AND g.node_id IS g0.node_id))"
    )
}

/// SQL CTEs `foreign_origin(id)` and `foreign_ids(id)`: the sessions of
/// `project` a node of `nodes` originated, and everything that inherits that
/// origin. Constant-false when `nodes` is empty.
pub(crate) fn foreign_ctes(project: &str, nodes: &str) -> String {
    let topology = foreign_principal("e.requested_by_session_id", "e.scope_version", nodes);
    format!(
        // sql-dynamic-ok: placeholders and predicates from this module
        // Enumerate the same principal/version pairs as foreign_principal
        // once, then seek each ledger's existing scope index. Starting with
        // the project scans every historical operation and parses its JSON.
        // DISTINCT preserves EXISTS semantics across repeated seat grants.
        // The topology arm starts from the project's executions and seeks
        // their attempts by execution (#6543): starting from the attempts'
        // session index read every attempt row of the store, ~94k cold pages
        // per call on the live hub, several calls per model admission under
        // the Store lock. CROSS JOIN only fixes the join order; the set is the
        // same.
        "foreign_scopes(manager,version) AS MATERIALIZED (
            SELECT DISTINCT g.seat_session_id,g0.grant_version
              FROM global_manager_grants g0 JOIN global_manager_grants g
                ON g.node_id IS g0.node_id AND g.grant_version>=g0.grant_version
             WHERE g0.node_id IN (SELECT value FROM json_each({nodes}))
         ), foreign_origin(id) AS (
            SELECT o.target_session_id FROM foreign_scopes f
              CROSS JOIN harness_manager_v2_operations o
             WHERE o.project_id={project} AND o.manager_session_id=f.manager
               AND o.scope_version=f.version
               AND o.kind='lifecycle_action' AND o.target_session_id IS NOT NULL
               AND json_extract(o.payload_json,'$.request.operation.action')
                 IN ('create_session','replace_lead','retry_lead','succeed_manager')
            UNION SELECT r.record_key FROM foreign_scopes f
              CROSS JOIN harness_manager_v2_records r
             WHERE r.project_id={project} AND r.manager_session_id=f.manager
               AND r.scope_version=f.version AND r.kind='resource_launch_origin'
            UNION SELECT a.session_id FROM manager_portfolio_appointments a
             WHERE json_array_length({nodes})>0 AND a.launch_project_id={project}
               AND a.grantor_node_id IN (SELECT value FROM json_each({nodes}))
            UNION SELECT t.session_id FROM topology_executions e
               CROSS JOIN topology_node_attempts t ON e.id=t.execution_id
             WHERE json_array_length({nodes})>0 AND e.project_id={project}
               AND e.requested_by_kind='manager' AND t.session_id IS NOT NULL AND {topology}
         ), foreign_ids(id) AS (
            SELECT id FROM foreign_origin
            UNION SELECT s.id FROM foreign_ids f JOIN sessions s ON s.continued_from=f.id
            UNION SELECT e.successor_session_id FROM foreign_ids f
              JOIN harness_manager_rotation_edges e ON e.predecessor_session_id=f.id
            UNION SELECT s.id FROM foreign_ids f JOIN sessions p ON p.id=f.id
              JOIN sessions s ON s.parent_id=p.id WHERE p.session_kind NOT IN ('Group','Epic')
         )"
    )
}

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn foreign_scopes_preserve_principal_grant_history_5303() {
        use super::*;
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE global_manager_grants (seat_session_id TEXT, grant_version INTEGER, node_id TEXT);
             INSERT INTO global_manager_grants VALUES
               ('old',1,'a'),('new',2,'a'),('new',3,'a'),('other',4,'b'),('null',5,NULL);",
        )
        .unwrap();
        let ctes = foreign_ctes("?1", "?2");
        let principal = foreign_principal("candidate.seat_session_id", "v.grant_version", "?2");
        let sql = format!(
            "WITH RECURSIVE {ctes}, expected(manager,version) AS (
               SELECT DISTINCT candidate.seat_session_id,v.grant_version
                 FROM global_manager_grants candidate CROSS JOIN global_manager_grants v
                WHERE {principal}
             ), delta AS (
               SELECT * FROM (SELECT * FROM expected EXCEPT SELECT * FROM foreign_scopes)
               UNION ALL
               SELECT * FROM (SELECT * FROM foreign_scopes EXCEPT SELECT * FROM expected)
             ) SELECT (SELECT count(*) FROM delta), (SELECT count(*) FROM foreign_scopes)"
        );
        for (nodes, count) in [("[]", 0), ("[\"a\"]", 4), ("[\"a\",\"b\"]", 5)] {
            let result: (i64, i64) = conn
                .query_row(&sql, params!["unused", nodes], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(result, (0, count), "nodes={nodes}");
        }
    }

    /// #6543: the foreign-origin topology arm drives from the project's
    /// executions and seeks attempts by execution id; it never walks the
    /// attempts' session index (every attempt row of the store).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn foreign_topology_arm_seeks_attempts_by_execution_6543() {
        use super::*;
        let store = crate::store::Store::open_in_memory().unwrap();
        let ctes = foreign_ctes("?1", "?2");
        let sql = format!("EXPLAIN QUERY PLAN WITH RECURSIVE {ctes} SELECT id FROM foreign_ids");
        let mut statement = store.conn.prepare(&sql).unwrap();
        let lines = statement
            .query_map(params![Some("p"), "[\"n\"]"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let joined = lines.join("\n");
        assert!(
            lines.iter().any(|line| line.starts_with(
                "SEARCH t USING INDEX sqlite_autoindex_topology_node_attempts_3 (execution_id=?)"
            )),
            "attempts are sought by execution:\n{joined}"
        );
        assert!(
            !joined.contains("idx_topology_node_attempts_session"),
            "the topology arm never walks the attempts' session index:\n{joined}"
        );
    }
}

impl ChargeScope {
    /// No portfolio node covers the project: nothing is attributed.
    pub(super) const fn plain() -> Self {
        Self {
            foreign: Vec::new(),
            below: Vec::new(),
        }
    }

    /// Nothing to attribute: the unattributed accounting applies unchanged.
    pub(crate) const fn is_plain(&self) -> bool {
        self.foreign.is_empty() && self.below.is_empty()
    }
}

impl Store {
    /// The charge of a project-level principal (a project manager, an area
    /// node): it sits below every portfolio node, so no node's origin is
    /// charged to it.
    pub(super) fn manager_v2_manager_charge(&self) -> Result<ChargeScope> {
        Ok(ChargeScope {
            foreign: self.portfolio_node_ids()?,
            below: Vec::new(),
        })
    }

    /// The charge of `chain[index]`, a node covering `project`: the origins
    /// of nodes whose lineage excludes it are foreign; the ledgers of the
    /// chain nodes below it are its own.
    pub(super) fn manager_v2_node_charge(
        &self,
        project: Uuid,
        chain: &[PortfolioHead],
        index: usize,
        epics: &[Uuid],
    ) -> Result<ChargeScope> {
        let node = chain[index].node_id;
        let mut foreign = Vec::new();
        for other in self.portfolio_node_ids()? {
            if !self.portfolio_lineage(other)?.contains(&node) {
                foreign.push(other);
            }
        }
        Ok(ChargeScope {
            foreign,
            below: chain[index + 1..]
                .iter()
                .map(|head| portfolio_coverage_config(project, head, epics))
                .collect(),
        })
    }

    /// Every portfolio node with a grant, active or not.
    fn portfolio_node_ids(&self) -> Result<Vec<Uuid>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT node_id FROM global_manager_grants WHERE node_id IS NOT NULL
             ORDER BY node_id",
        )?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.iter()
            .map(|id| {
                Uuid::parse_str(id).map_err(|_| refused("manager_v2_invalid_stored_identity"))
            })
            .collect()
    }

    /// Whether any of `ids` (a launch's session, its parent) carries an
    /// origin `charge` does not pay for.
    pub(super) fn manager_v2_charge_excludes(
        &self,
        project: Uuid,
        charge: &ChargeScope,
        ids: &[Uuid],
    ) -> Result<bool> {
        if charge.foreign.is_empty() || ids.is_empty() {
            return Ok(false);
        }
        Ok(!self
            .manager_v2_foreign_among(project, &charge.foreign, ids)?
            .is_empty())
    }

    fn manager_v2_foreign_among(
        &self,
        project: Uuid,
        foreign: &[Uuid],
        ids: &[Uuid],
    ) -> Result<HashSet<Uuid>> {
        let ctes = foreign_ctes("?1", "?2");
        let mut statement = self.conn.prepare(&format!(
            "WITH RECURSIVE {ctes} SELECT value FROM json_each(?3) WHERE value IN (SELECT id FROM foreign_ids)" // sql-dynamic-ok: static CTE text
        ))?;
        let rows = statement
            .query_map(
                params![
                    project.to_string(),
                    serde_json::to_string(foreign)?,
                    serde_json::to_string(ids)?
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.iter()
            .map(|id| {
                Uuid::parse_str(id).map_err(|_| refused("manager_v2_invalid_stored_identity"))
            })
            .collect()
    }

    /// The usage `charge` pays for: the live members of `config`'s
    /// cohort and of the ledgers below it, minus every foreign origin.
    /// `existing_session` replaces its own slot, as in the plain snapshot.
    /// `own_cohort` is `config`'s cohort when the caller already read it in
    /// this transaction with no write since (#6543).
    pub(super) fn manager_v2_charged_usage(
        &self,
        config: &HarnessManagerConfigV1,
        charge: &ChargeScope,
        provider: SessionProvider,
        existing_session: Option<Uuid>,
        own_cohort: Option<&[ManagerCohortMemberV2]>,
    ) -> Result<ChargedUsage> {
        let members = self.manager_v2_charged_members(config, charge, true, own_cohort)?;
        let active = &members.split.counted;
        let (count, provider_active, replaced) =
            rsi_common::provider_resources::resource_counts(active, provider, existing_session);
        Ok(ChargedUsage {
            active: count,
            provider_active,
            counted: active
                .keys()
                .copied()
                .filter(|id| Some(*id) != replaced)
                .collect(),
            seat_active: members.split.seat_active.keys().copied().collect(),
            existing_holds_seat: members.split.holds_seat(existing_session),
            ledgers: members.ledgers,
        })
    }

    /// The live members `charge` pays for in `config`'s cohort and
    /// the ledgers below it, minus every foreign origin: the one computation
    /// behind both the gate ([`Self::manager_v2_charged_usage`]) and the
    /// resource snapshot (#1336), so a reader sees what the gate enforces.
    /// `enforce_budget` refuses a cohort over [`COHORT_BUDGET`] (the gate);
    /// the snapshot reports it instead.
    ///
    /// `own_cohort` is `config`'s cohort when the caller already read it in
    /// this pass (#2494); the ledgers below it are always read here.
    pub(super) fn manager_v2_charged_members(
        &self,
        config: &HarnessManagerConfigV1,
        charge: &ChargeScope,
        enforce_budget: bool,
        own_cohort: Option<&[ManagerCohortMemberV2]>,
    ) -> Result<ChargedMembers> {
        let mut active = BTreeMap::new();
        let mut reservations = std::collections::BTreeSet::new();
        let mut ledgers = Vec::new();
        for (index, scope) in std::iter::once(config)
            .chain(charge.below.iter())
            .enumerate()
        {
            let read;
            let cohort = match own_cohort {
                Some(cohort) if index == 0 => cohort,
                _ => {
                    read = self.manager_v2_cohort(scope)?;
                    &read
                }
            };
            let rotation = self.manager_v2_resource_reservations(scope, cohort)?;
            reservations.extend(rotation.keys().copied());
            for (id, member_provider) in self.manager_v2_active_members(cohort, &rotation)? {
                active.entry(id).or_insert(member_provider);
            }
            ledgers.push((scope.manager_session_id, scope.row_version));
        }
        if enforce_budget && active.len() > COHORT_BUDGET {
            return Err(refused("manager_v2_cohort_subdivision_required"));
        }
        if !charge.foreign.is_empty() && !active.is_empty() {
            let ids: Vec<Uuid> = active.keys().copied().collect();
            for id in self.manager_v2_foreign_among(config.project_id, &charge.foreign, &ids)? {
                active.remove(&id);
            }
        }
        // #235: only `config`'s own seat lineage is excluded; a seat a node
        // below appointed still fills this principal's caps (#1314, #1330).
        let split = self.manager_v2_split_seat(config, active, &reservations)?;
        Ok(ChargedMembers { split, ledgers })
    }

    /// The spend `charge` pays for over `ledgers` (from
    /// [`Self::manager_v2_charged_members`]): the scoped spend of those
    /// ledgers minus every foreign origin. Kept apart from the members because
    /// it re-derives the whole ledger history; the gate reads it only under a
    /// spend cap (#6581).
    pub(super) fn manager_v2_charged_spend(
        &self,
        config: &HarnessManagerConfigV1,
        charge: &ChargeScope,
        ledgers: &[(Uuid, i64)],
    ) -> Result<(f64, i64)> {
        self.manager_v2_scoped_spend(config, ledgers, &charge.foreign)
    }

    /// The usage the gate charges `config`'s own policy for a new `provider`
    /// launch: `(active, provider_active, known_spend_usd,
    /// unknown_spend_observations)`. Lets a test hold the resource snapshot
    /// to the gate's numbers (#1336).
    #[cfg(test)]
    pub(crate) fn manager_v2_own_charged_usage_for_test(
        &self,
        config: &HarnessManagerConfigV1,
        provider: SessionProvider,
    ) -> Result<(u64, u64, Option<f64>, u64)> {
        let charge = self.manager_v2_own_charge(config)?;
        let usage = self.manager_v2_charged_usage(config, &charge, provider, None, None)?;
        let (known, unknown) = self.manager_v2_charged_spend(config, &charge, &usage.ledgers)?;
        let (known, unknown) = spend_observation(known, unknown);
        Ok((usage.active, usage.provider_active, known, unknown))
    }

    /// The charge the resource gate applies to `config`'s own policy
    /// ([`Self::manager_v2_resource_gate_with`]): its node's charge when it
    /// heads a portfolio chain node, otherwise the project-level charge, and
    /// the plain (unattributed) scope when no portfolio node covers the
    /// project.
    pub(crate) fn manager_v2_own_charge(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<ChargeScope> {
        let chain = self.portfolio_chain_heads(config.project_id)?;
        if chain.is_empty() {
            return Ok(ChargeScope::plain());
        }
        match chain.iter().position(|head| {
            config.manager_session_id == head.seat_root && config.row_version == head.epoch
        }) {
            Some(index) => {
                let epics = self.global_project_epics(config.project_id)?;
                self.manager_v2_node_charge(config.project_id, &chain, index, &epics)
            }
            None => self.manager_v2_manager_charge(),
        }
    }
}
