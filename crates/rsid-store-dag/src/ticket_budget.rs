//! Ticket launch policy and scoped ledger reads (#5689).
//! Policy is journalled in the existing Issue launch binding, never a setting.
pub mod consult;
use crate::{
    Store,
    error::{DaemonError, Result},
};
use rsi_common::ticket_budget::{
    COST_UNKNOWN, LIMIT_INPUT_KEY, POLICY_CONFLICT, RECORD_INPUT_KEY, TicketBudget,
};
use rsid_core::store_query::QueryId;
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

fn denied(code: &str) -> DaemonError {
    DaemonError::PolicyDenied(code.into())
}

fn collect_budget(budgets: &mut Vec<TicketBudget>, json: &str) -> Result<()> {
    let budget: TicketBudget = serde_json::from_str(json).map_err(|_| denied(COST_UNKNOWN))?;
    if budgets
        .iter()
        .any(|b| b.issue_id == budget.issue_id && b != &budget)
    {
        return Err(denied(POLICY_CONFLICT));
    }
    if !budgets.contains(&budget) {
        budgets.push(budget);
    }
    Ok(())
}

macro_rules! session_ancestry_cte {
    () => {
        "WITH RECURSIVE up(id) AS (
         SELECT ?1 UNION SELECT ?2 WHERE ?2 IS NOT NULL
         UNION SELECT s.parent_id FROM sessions s JOIN up ON s.id=up.id WHERE s.parent_id IS NOT NULL
         UNION SELECT s.continued_from FROM sessions s JOIN up ON s.id=up.id WHERE s.continued_from IS NOT NULL
         LIMIT 129)"
    };
}

/// Runs inside every lifecycle admission's writer transaction, under the Store
/// lock. CROSS JOIN pins the join order to this session's ancestry: a planner
/// choice that drives from the whole attempt ledger and parses each project's
/// operations per attempt takes minutes and trips the daemon watchdog.
const SESSION_TICKET_BUDGETS_SQL: &str = concat!(
    session_ancestry_cte!(),
    ",
     total(n) AS MATERIALIZED (SELECT COUNT(*) FROM up),
     ticket_issues(project_id,id) AS MATERIALIZED (
         SELECT DISTINCT i.project_id,i.id FROM up
         CROSS JOIN topology_node_attempts a ON a.session_id=up.id
         CROSS JOIN topology_executions x ON x.id=a.execution_id
         CROSS JOIN issues i ON i.project_id=x.project_id AND i.display_number=json_extract(x.input_json,'$.issue.display_number')
           AND json_extract(x.input_json,'$.issue.project_id')=x.project_id
         UNION
         SELECT i.project_id,i.id FROM up
         CROSS JOIN harness_manager_v2_operations o INDEXED BY harness_manager_v2_operation_lifecycle_target
           ON o.target_session_id=up.id
         CROSS JOIN manager_review_assignments r ON r.action_operation_id=o.id
         CROSS JOIN topology_node_attempts a ON a.id=json_extract(r.request_json,'$.topology_attempt_id')
         CROSS JOIN topology_executions x ON x.id=a.execution_id
         CROSS JOIN issues i ON i.project_id=x.project_id AND i.display_number=json_extract(x.input_json,'$.issue.display_number')
           AND json_extract(x.input_json,'$.issue.project_id')=x.project_id
         WHERE o.kind='lifecycle_action')
     SELECT total.n,json_extract(o.payload_json,'$.issue_binding.ticket_budget')
     FROM total CROSS JOIN up
     CROSS JOIN harness_manager_v2_operations o INDEXED BY harness_manager_v2_operation_lifecycle_target
       ON o.target_session_id=up.id
     WHERE o.kind='lifecycle_action' AND json_extract(o.payload_json,'$.issue_binding.ticket_budget') IS NOT NULL
     UNION ALL
     SELECT total.n,json_extract(o.payload_json,'$.issue_binding.ticket_budget')
     FROM total CROSS JOIN ticket_issues t
     CROSS JOIN harness_manager_v2_operations o INDEXED BY issue_board_operation_binding
       ON json_extract(o.payload_json,'$.issue_binding.issue_id')=+t.id
     WHERE o.kind='lifecycle_action' AND o.project_id=t.project_id
       AND json_extract(o.payload_json,'$.issue_binding.issue_id') IS NOT NULL
       AND json_extract(o.payload_json,'$.issue_binding.ticket_budget') IS NOT NULL
     UNION ALL SELECT total.n,NULL FROM total"
);

// #5689: the budget each run in this ancestry recorded at acceptance, by primary key only (#5721).
const SESSION_RUN_TICKET_BUDGETS_SQL: &str = concat!(
    session_ancestry_cte!(),
    ",
     runs(id) AS MATERIALIZED (
         SELECT a.execution_id FROM up
         CROSS JOIN topology_node_attempts a ON a.session_id=up.id
         UNION
         SELECT a.execution_id FROM up
         CROSS JOIN harness_manager_v2_operations o INDEXED BY harness_manager_v2_operation_lifecycle_target
           ON o.target_session_id=up.id
         CROSS JOIN manager_review_assignments r ON r.action_operation_id=o.id
         CROSS JOIN topology_node_attempts a ON a.id=json_extract(r.request_json,'$.topology_attempt_id')
         WHERE o.kind='lifecycle_action')
     SELECT json_extract(x.input_json,'$.ticket_budget') FROM runs
     CROSS JOIN topology_executions x ON x.id=runs.id
     WHERE json_extract(x.input_json,'$.ticket_budget') IS NOT NULL"
);

// #5689: over the ancestry cap only; false proves neither source holds a budget the walk could miss.
const ANY_TICKET_BUDGET_SQL: &str = r#"SELECT EXISTS(SELECT 1 FROM harness_manager_v2_operations
     WHERE kind='lifecycle_action' AND json_extract(payload_json,'$.issue_binding.ticket_budget') IS NOT NULL)
   OR EXISTS(SELECT 1 FROM topology_executions
     WHERE instr(input_json,'"ticket_budget":')>0 AND json_extract(input_json,'$.ticket_budget') IS NOT NULL)"#;

const ISSUE_TICKET_BUDGET_SQL: &str = r#"SELECT json_extract(payload_json,'$.issue_binding.ticket_budget')
     FROM harness_manager_v2_operations
     WHERE kind='lifecycle_action' AND json_extract(payload_json,'$.issue_binding.issue_id')=?1
       AND json_extract(payload_json,'$.issue_binding.ticket_budget') IS NOT NULL
   UNION ALL
   SELECT json_extract(input_json,'$.ticket_budget') FROM topology_executions
     WHERE project_id=(SELECT project_id FROM issues WHERE id=?1)
       AND instr(input_json,'"ticket_budget":')>0
       AND json_extract(input_json,'$.ticket_budget.issue_id')=?1
   LIMIT 1"#;

const ISSUE_ALREADY_LAUNCHED_SQL: &str = "SELECT EXISTS(SELECT 1 FROM topology_executions
     WHERE project_id=?1 AND json_extract(input_json,'$.issue.display_number')=?2
       AND json_extract(input_json,'$.issue.project_id')=?1)
   OR EXISTS(SELECT 1 FROM harness_manager_v2_operations
     WHERE project_id=?1 AND kind='lifecycle_action'
       AND json_extract(payload_json,'$.issue_binding.issue_id')=?3)";

/// Includes failed calls: a failed HTTP attempt may still have been billed.
#[derive(Debug, Default, PartialEq)]
pub struct TicketSpend {
    pub known_usd: f64,
    pub unknown: u64,
}

#[rsid_store_ext::store_ext(TicketBudgetStore)]
impl Store {
    /// Every budget of a session's ancestry applies (including a separately
    /// budgeted child ticket). Malformed policy fails closed. So does traversal
    /// truncation while any ticket budget exists anywhere, since the walk could
    /// have missed it; with none in the ledger there is nothing to miss.
    /// `parent` covers a child not yet inserted at launch admission.
    pub fn session_ticket_budgets(
        &self,
        session: Uuid,
        parent: Option<Uuid>,
    ) -> Result<Vec<TicketBudget>> {
        // Named in slow-hold and watchdog records while the ancestry walk
        // runs under the Store lock (#5835); rows are stepped lazily below.
        let _query = rsid_core::store_query::enter(QueryId::Q02TicketBudgetAncestry);
        let mut stmt = self.conn.prepare(SESSION_TICKET_BUDGETS_SQL)?;
        let rows = stmt.query_map(
            params![session.to_string(), parent.map(|v| v.to_string())],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, Option<String>>(1)?)),
        )?;
        let mut budgets = Vec::new();
        for row in rows {
            let (count, json) = row?;
            if count > 128 {
                let _scan = rsid_core::store_query::enter(QueryId::TicketBudgetAnyBinding);
                let any_budget: bool = self
                    .conn
                    .query_row(ANY_TICKET_BUDGET_SQL, [], |r| r.get(0))
                    .map_err(|_| denied(COST_UNKNOWN))?;
                return if any_budget {
                    Err(denied(COST_UNKNOWN))
                } else {
                    Ok(Vec::new())
                };
            }
            if let Some(json) = json {
                collect_budget(&mut budgets, &json)?;
            }
        }
        let mut stmt = self.conn.prepare(SESSION_RUN_TICKET_BUDGETS_SQL)?;
        let rows = stmt.query_map(
            params![session.to_string(), parent.map(|v| v.to_string())],
            |r| r.get::<_, String>(0),
        )?;
        for row in rows {
            collect_budget(&mut budgets, &row.map_err(|_| denied(COST_UNKNOWN))?)?;
        }
        budgets.sort_by_key(|b| b.issue_id);
        Ok(budgets)
    }

    pub fn issue_ticket_budget(&self, issue: Uuid) -> Result<Option<TicketBudget>> {
        let json: Option<String> = self
            .conn
            .query_row(ISSUE_TICKET_BUDGET_SQL, [issue.to_string()], |r| r.get(0))
            .optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(|_| denied(COST_UNKNOWN)))
            .transpose()
    }

    // #5689: runs under the accepting lock, so one Issue gets one immutable policy.
    pub fn record_run_ticket_budget(
        &self,
        project: Option<Uuid>,
        inputs: &mut serde_json::Value,
    ) -> Result<()> {
        let Some(object) = inputs.as_object_mut() else {
            return Ok(());
        };
        if object.contains_key(RECORD_INPUT_KEY) {
            return Err(DaemonError::InvalidParam(format!(
                "inputs.{RECORD_INPUT_KEY} is reserved; pass inputs.{LIMIT_INPUT_KEY}"
            )));
        }
        let requested = object
            .remove(LIMIT_INPUT_KEY)
            .map(|value| {
                value.as_u64().ok_or_else(|| {
                    DaemonError::InvalidParam(format!(
                        "inputs.{LIMIT_INPUT_KEY} must be a whole number of micro USD"
                    ))
                })
            })
            .transpose()?;
        let named = project.map(|id| id.to_string());
        let number = object
            .get("issue")
            .filter(|issue| {
                issue.get("project_id").and_then(serde_json::Value::as_str) == named.as_deref()
            })
            .and_then(|issue| issue.get("display_number"))
            .and_then(serde_json::Value::as_i64);
        let issue = match (project, number) {
            (Some(project), Some(number)) => self
                .get_issue_by_display_number(project, number)?
                .map(|issue| (project, number, issue.id)),
            _ => None,
        };
        let Some((project, number, issue)) = issue else {
            return match requested {
                Some(_) => Err(DaemonError::InvalidParam(format!(
                    "inputs.{LIMIT_INPUT_KEY} needs inputs.issue, an Issue of the run's project"
                ))),
                None => Ok(()),
            };
        };
        let budget = match (self.issue_ticket_budget(issue)?, requested) {
            (Some(recorded), Some(limit)) if recorded.limit_micro_usd != limit => {
                return Err(denied(POLICY_CONFLICT));
            }
            (Some(recorded), _) => recorded,
            (None, None) => return Ok(()),
            (None, Some(limit_micro_usd)) => {
                // #5705: an earlier unlimited launch may still own a controller with no guard.
                let launched: bool = self.conn.query_row(
                    ISSUE_ALREADY_LAUNCHED_SQL,
                    params![project.to_string(), number, issue.to_string()],
                    |r| r.get(0),
                )?;
                if launched {
                    return Err(denied(POLICY_CONFLICT));
                }
                TicketBudget {
                    issue_id: issue,
                    limit_micro_usd,
                }
            }
        };
        object.insert(RECORD_INPUT_KEY.into(), serde_json::to_value(budget)?);
        Ok(())
    }

    /// Scoped members, including pending launches, reviewers, topology nodes,
    /// children and rotations. Never scans another ticket's invocation ledger.
    pub fn ticket_budget_members(&self, budget: &TicketBudget) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "WITH RECURSIVE ticket_issues(id) AS (
                SELECT ?1 UNION SELECT json_extract(payload_json,'$.issue_binding.issue_id')
                  FROM harness_manager_v2_operations WHERE kind='lifecycle_action'
                   AND json_extract(payload_json,'$.issue_binding.ticket_budget.issue_id')=?1),
             members(id) AS (
                SELECT target_session_id FROM harness_manager_v2_operations
                 WHERE kind='lifecycle_action' AND target_session_id IS NOT NULL
                   AND json_extract(payload_json,'$.issue_binding.ticket_budget.issue_id')=?1
                UNION SELECT a.session_id FROM topology_node_attempts a
                  JOIN topology_executions x ON x.id=a.execution_id
                  JOIN issues i ON i.project_id=x.project_id AND i.display_number=json_extract(x.input_json,'$.issue.display_number')
                    AND json_extract(x.input_json,'$.issue.project_id')=x.project_id
                  WHERE i.id IN (SELECT id FROM ticket_issues) AND a.session_id IS NOT NULL
                UNION SELECT r.reviewer_session_id FROM manager_review_assignments r
                  JOIN topology_node_attempts a ON a.id=json_extract(r.request_json,'$.topology_attempt_id')
                  JOIN topology_executions x ON x.id=a.execution_id
                  JOIN issues i ON i.project_id=x.project_id AND i.display_number=json_extract(x.input_json,'$.issue.display_number')
                    AND json_extract(x.input_json,'$.issue.project_id')=x.project_id
                  WHERE i.id IN (SELECT id FROM ticket_issues) AND r.reviewer_session_id IS NOT NULL
                UNION SELECT s.id FROM sessions s JOIN members m ON s.parent_id=m.id
                UNION SELECT s.id FROM sessions s JOIN members m ON s.continued_from=m.id
                LIMIT 4097)
             SELECT id FROM members")?;
        let members = stmt
            .query_map([budget.issue_id.to_string()], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if members.len() > 4096 {
            return Err(denied(COST_UNKNOWN));
        }
        Ok(members)
    }

    pub fn ticket_spend(&self, budget: &TicketBudget) -> Result<TicketSpend> {
        let ids = serde_json::to_string(&self.ticket_budget_members(budget)?)?;
        let (known, unknown): (f64, u64) = self.conn.query_row(
            concat!(
                "WITH ids(id) AS (SELECT value FROM json_each(?1)),
             costs AS (
               SELECT CASE WHEN m.estimated_cost_usd<0 THEN NULL ELSE ci.cost_increment_usd END cost
               FROM model_invocations m JOIN (",
                crate::cost_sql::cost_increment_for_ids_sql!(),
                ") ci ON ci.invocation_id=m.id
               WHERE m.admission_status='admitted'
                 AND (m.status<>'running' OR m.estimated_cost_usd IS NOT NULL
                   OR NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id=m.session_id
                     AND s.status IN ('Starting','Running','WaitingApproval')))
               UNION ALL SELECT CASE r.state WHEN 'completed' THEN r.cost_micro / 1000000.0 WHEN 'failed' THEN r.cost_micro / 1000000.0 WHEN 'unknown' THEN NULL
                   ELSE r.reserved_micro / 1000000.0 END
                 FROM consult_tickets t JOIN consult_requests r ON r.id=t.consult
                 WHERE t.ticket=?2 AND r.state<>'unspent')
             SELECT COALESCE(SUM(cost),0),COALESCE(SUM(cost IS NULL),0) FROM costs"
            ),
            params![ids, budget.issue_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if !known.is_finite() || known < 0.0 {
            return Err(denied(COST_UNKNOWN));
        }
        Ok(TicketSpend {
            known_usd: known,
            unknown,
        })
    }

    /// A crash or interrupted settlement must not turn an unpriced call into
    /// zero. Only the controller's own pre-admitted first call is exempt.
    pub fn ticket_session_has_unsettled_call(&self, session: Uuid, pending: Uuid) -> Result<bool> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM model_invocations WHERE session_id=?1 AND admission_status='admitted' AND status='running' AND id<>?2)", params![session.to_string(), pending.to_string()], |r|r.get(0))?)
    }

    /// Used only on a finite-budget refusal; the normal session lifecycle
    /// retains the same typed code when it tears down the provider task.
    pub fn record_ticket_budget_stop(&self, session: Uuid, code: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET stop_reason=?2 WHERE id=?1",
            params![session.to_string(), code],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
