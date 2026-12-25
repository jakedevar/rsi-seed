use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rsi_common::dispatch_scope::{DispatchScope, DispatchScopeInheritance, DispatchScopeRequest};
use rsi_common::statements;
use rsi_common::types::{ISSUE_DISPATCH_AUTO_LABEL, Issue};
use rusqlite::{Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn key(project: Uuid) -> String {
    format!("dispatch_scope:v1:{project}")
}

fn invalid(code: &str) -> DaemonError {
    DaemonError::InvalidParam(code.into())
}

fn decode(raw: Option<&str>) -> Result<DispatchScope> {
    match raw {
        None => Ok(DispatchScope::Project {}),
        Some(value) => serde_json::from_str(value).map_err(|_| invalid("dispatch_scope_malformed")),
    }
}

fn receipt_scope(scope: &Value) -> Value {
    match scope["mode"].as_str() {
        Some("restricted") => json!({
            "mode": "restricted",
            "initiative_ids": scope["initiative_ids"],
            "issue_count": scope["issue_ids"].as_array().map_or(0, Vec::len),
        }),
        Some("project") => json!({"mode": "project", "issue_count": 0}),
        _ => json!({"mode": "malformed"}),
    }
}

fn compact_receipt(mut result: Value) -> Value {
    result["scope"] = receipt_scope(&result["scope"]);
    result["provenance"]["previous"] = receipt_scope(&result["provenance"]["previous"]);
    result
}

#[derive(Debug)]
pub struct DispatchPolicy {
    project: Uuid,
    allowed: Result<Option<RestrictedMembership>>,
}

#[derive(Debug)]
struct RestrictedMembership {
    direct: BTreeSet<Uuid>,
    inherited: BTreeMap<Uuid, DispatchScopeInheritance>,
}

impl DispatchPolicy {
    pub fn load(store: &Store, project: Uuid) -> Self {
        let allowed = saved_scope(store, project).and_then(|scope| resolve(store, project, scope));
        if let Err(error) = &allowed {
            tracing::warn!(%project, %error, "automatic starts blocked by invalid dispatch scope");
        }
        Self { project, allowed }
    }

    pub fn preview(
        store: &Store,
        project: Uuid,
        proposed: Option<DispatchScope>,
    ) -> Result<(DispatchScope, Self)> {
        let (scope, allowed) = match proposed {
            Some(scope) => {
                validate_issue_ids(store, project, &scope)?;
                let allowed = resolve(store, project, scope.clone())?;
                (scope, Ok(allowed))
            }
            None => {
                let scope = saved_scope(store, project)?;
                let allowed = resolve(store, project, scope.clone());
                (scope, allowed)
            }
        };
        Ok((scope, Self { project, allowed }))
    }

    pub fn refusal(&self, issue: &Issue) -> Option<&'static str> {
        match &self.allowed {
            Err(DaemonError::InvalidParam(code)) if code == "dispatch_scope_unknown_initiative" => {
                Some("dispatch_scope_unknown_initiative")
            }
            Err(DaemonError::InvalidParam(code)) if code == "dispatch_scope_malformed" => {
                Some("dispatch_scope_malformed")
            }
            Err(_) => Some("dispatch_scope_unreadable"),
            Ok(membership)
                if issue.project_id != self.project
                    || membership.as_ref().is_some_and(|scope| {
                        !scope.direct.contains(&issue.id)
                            && !scope.inherited.contains_key(&issue.id)
                    }) =>
            {
                Some("outside_dispatch_scope")
            }
            Ok(_) => None,
        }
    }

    pub fn inheritance(&self, issue_id: Uuid) -> Option<&DispatchScopeInheritance> {
        self.allowed
            .as_ref()
            .ok()?
            .as_ref()?
            .inherited
            .get(&issue_id)
    }
}

fn saved_scope(store: &Store, project: Uuid) -> Result<DispatchScope> {
    decode(store.get_daemon_setting(&key(project))?.as_deref())
}

fn validate_initiatives(store: &Store, project: Uuid, scope: &DispatchScope) -> Result<()> {
    let DispatchScope::Restricted { initiative_ids, .. } = scope else {
        return Ok(());
    };
    if !initiative_ids.is_empty() {
        let roots = serde_json::to_string(&initiative_ids)?;
        let unknown: bool = store.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM json_each(?1) r WHERE NOT EXISTS
             (SELECT 1 FROM initiatives i WHERE i.id=r.value AND i.project_id=?2))",
            params![roots, project.to_string()],
            |row| row.get(0),
        )?;
        if unknown {
            return Err(invalid("dispatch_scope_unknown_initiative"));
        }
    }
    Ok(())
}

fn validate_issue_ids(store: &Store, project: Uuid, scope: &DispatchScope) -> Result<()> {
    if let DispatchScope::Restricted { issue_ids, .. } = scope {
        let unknown: bool = store.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM json_each(?1) r WHERE NOT EXISTS
             (SELECT 1 FROM issues i WHERE i.id=r.value AND i.project_id=?2))",
            params![serde_json::to_string(issue_ids)?, project.to_string()],
            |row| row.get(0),
        )?;
        if unknown {
            return Err(invalid("dispatch_scope_unknown_issue"));
        }
    }
    Ok(())
}

fn resolve(
    store: &Store,
    project: Uuid,
    scope: DispatchScope,
) -> Result<Option<RestrictedMembership>> {
    validate_initiatives(store, project, &scope)?;
    let DispatchScope::Restricted {
        initiative_ids,
        issue_ids,
    } = scope
    else {
        return Ok(None);
    };
    let mut direct = issue_ids.clone();
    if !initiative_ids.is_empty() {
        let roots = serde_json::to_string(&initiative_ids)?;
        let mut query = store.conn.prepare(
            "WITH RECURSIVE tree(id) AS (
                SELECT value FROM json_each(?1)
                UNION SELECT i.id FROM tree JOIN initiatives i ON i.parent_id=tree.id WHERE i.project_id=?2
             )
             SELECT l.issue_id FROM tree JOIN initiative_issues l ON l.initiative_id=tree.id
             WHERE l.project_id=?2 AND l.unlinked_at IS NULL")?;
        for row in query.query_map(params![roots, project.to_string()], |row| {
            row.get::<_, String>(0)
        })? {
            direct
                .insert(Uuid::parse_str(&row?).map_err(|_| invalid("dispatch_scope_unreadable"))?);
        }
    }
    let inherited = statement_membership(store, project, &issue_ids, &direct)?;
    Ok(Some(RestrictedMembership { direct, inherited }))
}

fn statement_membership(
    store: &Store,
    project: Uuid,
    named: &BTreeSet<Uuid>,
    direct: &BTreeSet<Uuid>,
) -> Result<BTreeMap<Uuid, DispatchScopeInheritance>> {
    let mut inherited = BTreeMap::new();
    let Some(board) =
        super::statements::board(project).filter(|board| board.fresh && !named.is_empty())
    else {
        return Ok(inherited);
    };
    let tree: BTreeMap<_, _> = board
        .phi
        .statements()
        .iter()
        .map(|statement| {
            (
                statement.id.as_str(),
                (
                    statement.parent.as_deref(),
                    statements::issue_id(project, &statement.id),
                ),
            )
        })
        .collect();
    if !tree.values().any(|(_, id)| named.contains(id)) {
        return Ok(inherited);
    }
    let actors: BTreeMap<_, _> = tree
        .iter()
        .map(|(&name, &(_, id))| (id, statements::actor_label(name)))
        .collect();
    let mut query = store.conn.prepare(
        "SELECT i.id FROM json_each(?1) s JOIN issues i ON i.id=s.key
         WHERE i.project_id=?2 AND EXISTS (
             SELECT 1 FROM issue_events e WHERE e.issue_id=i.id
               AND e.operation='created' AND e.actor_kind='system' AND e.actor_label=s.value
         )",
    )?;
    let bound = query
        .query_map(
            params![serde_json::to_string(&actors)?, project.to_string()],
            |row| row.get::<_, String>(0),
        )?
        .map(|id| Uuid::parse_str(&id?).map_err(|_| invalid("dispatch_scope_unreadable")))
        .collect::<Result<BTreeSet<_>>>()?;
    for &(mut parent, id) in tree.values() {
        if direct.contains(&id) || !bound.contains(&id) {
            continue;
        }
        while let Some(ancestor) = parent {
            let Some(&(next, ancestor_id)) = tree.get(ancestor) else {
                break;
            };
            if named.contains(&ancestor_id) && bound.contains(&ancestor_id) {
                inherited.insert(
                    id,
                    DispatchScopeInheritance {
                        ancestor_issue_id: ancestor_id,
                        ancestor_statement: ancestor.to_owned(),
                        rolling_tip: board.tip.clone(),
                    },
                );
                break;
            }
            parent = next;
        }
    }
    Ok(inherited)
}

enum ScopeChange {
    Replace(DispatchScope),
    Add(Uuid),
    Remove(Uuid),
}

impl ScopeChange {
    fn edit(&self) -> Value {
        match self {
            Self::Replace(_) => Value::Null,
            Self::Add(issue) => json!({"action":"add","issue_id":issue}),
            Self::Remove(issue) => json!({"action":"remove","issue_id":issue}),
        }
    }

    fn apply(
        self,
        store: &Store,
        project: Uuid,
        current: &Result<DispatchScope>,
    ) -> Result<DispatchScope> {
        let (issue_id, add) = match self {
            Self::Replace(scope) => return Ok(scope),
            Self::Add(id) => (id, true),
            Self::Remove(id) => (id, false),
        };
        let mut scope = match current {
            Ok(scope) => scope.clone(),
            Err(DaemonError::InvalidParam(code)) => return Err(invalid(code)),
            Err(_) => return Err(invalid("dispatch_scope_unreadable")),
        };
        let DispatchScope::Restricted { issue_ids, .. } = &mut scope else {
            return Err(invalid("dispatch_scope_not_restricted"));
        };
        if store.get_issue_in_project(project, issue_id)?.is_none() {
            return Err(invalid("dispatch_scope_unknown_issue"));
        }
        if add {
            issue_ids.insert(issue_id);
        } else {
            issue_ids.remove(&issue_id);
        }
        Ok(scope)
    }
}

impl Store {
    pub fn dispatch_scope_excludes_filing(&self, caller: Uuid, issue: &Issue) -> bool {
        issue
            .labels
            .iter()
            .any(|label| label.trim().eq_ignore_ascii_case(ISSUE_DISPATCH_AUTO_LABEL))
            && self
                .dispatch_scope_preview_project(caller, Some(issue.project_id))
                .is_ok()
            && DispatchPolicy::load(self, issue.project_id)
                .refusal(issue)
                .is_some()
    }

    /// # Errors
    /// The caller is not the appointed manager holding `IssueCoordinate`.
    pub fn coordinator_project_tx(tx: &Transaction<'_>, caller: Uuid) -> Result<Uuid> {
        Ok(Self::resolve_agent_issue_coordinator_authority_tx(tx, caller)?.project_id)
    }

    /// # Errors
    /// A store failure.
    pub fn satellite_placement_setting(&self, name: &str) -> Result<Option<String>> {
        self.get_daemon_setting(&format!("satellite_placement:v1:{name}"))
    }

    /// # Errors
    /// A store failure.
    pub fn set_satellite_placement_setting(&self, name: &str, value: &str) -> Result<()> {
        self.set_daemon_setting(&format!("satellite_placement:v1:{name}"), value)
    }

    pub fn dispatch_scope_preview_project(
        &self,
        caller: Uuid,
        target: Option<Uuid>,
    ) -> Result<Uuid> {
        let tx = self.conn.unchecked_transaction()?;
        manager_project(&tx, caller, target)
    }

    pub fn dispatch_scope_control(
        &self,
        caller: Option<Uuid>,
        request: DispatchScopeRequest,
    ) -> Result<Value> {
        request.validate().map_err(invalid)?;
        let (target, change) = match request {
            // #8646: placement requests are served by rsid-store-dag's satellite_placement.
            DispatchScopeRequest::PlacementGet { .. }
            | DispatchScopeRequest::PlacementSet { .. }
            | DispatchScopeRequest::PlacementVeto { .. }
            | DispatchScopeRequest::PlacementPeers {} => {
                return Err(invalid("dispatch_scope_invalid_request"));
            }
            DispatchScopeRequest::Get { project_id } => (project_id, None),
            DispatchScopeRequest::Set {
                project_id,
                initiative_ids,
                issue_ids,
                idempotency_key,
            } => (
                project_id,
                Some((
                    ScopeChange::Replace(DispatchScope::Restricted {
                        initiative_ids,
                        issue_ids,
                    }),
                    idempotency_key,
                )),
            ),
            DispatchScopeRequest::Clear {
                project_id,
                idempotency_key,
            } => (
                project_id,
                Some((
                    ScopeChange::Replace(DispatchScope::Project {}),
                    idempotency_key,
                )),
            ),
            DispatchScopeRequest::Add {
                project_id,
                issue_id,
                idempotency_key,
            } => (
                project_id,
                Some((ScopeChange::Add(issue_id), idempotency_key)),
            ),
            DispatchScopeRequest::Remove {
                project_id,
                issue_id,
                idempotency_key,
            } => (
                project_id,
                Some((ScopeChange::Remove(issue_id), idempotency_key)),
            ),
        };
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let project = if let Some(session) = caller {
            manager_project(&tx, session, target)?
        } else {
            let id = target.ok_or_else(|| invalid("dispatch_scope_invalid_request"))?;
            if self.get_project(id)?.is_none() {
                return Err(invalid("dispatch_scope_unknown_project"));
            }
            id
        };
        let setting = key(project);
        let provenance = format!("{setting}:provenance");
        let (current, damaged) = match self.get_daemon_setting(&setting) {
            Ok(raw) => (decode(raw.as_deref()), raw),
            Err(_) => {
                let bytes: String = tx.query_row(
                    "SELECT hex(value) FROM daemon_settings WHERE key=?1",
                    [&setting],
                    |row| row.get(0),
                )?;
                (
                    Err(invalid("dispatch_scope_unreadable")),
                    Some(format!("hex:{bytes}")),
                )
            }
        };
        let Some((change, token)) = change else {
            let scope = current?;
            validate_initiatives(self, project, &scope)?;
            let last = self
                .get_daemon_setting(&provenance)?
                .map(|value| serde_json::from_str::<Value>(&value))
                .transpose()?;
            return Ok(json!({"project_id":project, "scope":scope, "provenance":last}));
        };
        let actor = caller.map_or_else(|| "operator".to_owned(), |id| id.to_string());
        let receipt = format!("{setting}:receipt:{actor}:{token}");
        let edit = change.edit();
        if let Some(saved) = self.get_daemon_setting(&receipt)? {
            let mut result: Value = serde_json::from_str(&saved)?;
            if result["provenance"]["edit"] != edit
                || matches!(&change, ScopeChange::Replace(scope) if result["scope"] != json!(scope))
            {
                return Err(invalid("dispatch_scope_idempotency_conflict"));
            }
            result["deduplicated"] = json!(true);
            return Ok(if caller.is_some() {
                compact_receipt(result)
            } else {
                result
            });
        }
        let scope = change.apply(self, project, &current)?;
        validate_initiatives(self, project, &scope)?;
        validate_issue_ids(self, project, &scope)?;
        let changed = current.as_ref().ok() != Some(&scope);
        let previous = current
            .map(|value| json!(value))
            .unwrap_or_else(|_| json!({"malformed":damaged}));
        let mut decision = json!({"actor":actor, "at":Utc::now().to_rfc3339_opts(SecondsFormat::Nanos,true), "previous":previous});
        if !edit.is_null() {
            decision["edit"] = edit;
        }
        if changed {
            self.set_daemon_setting(&setting, &serde_json::to_string(&scope)?)?;
            self.set_daemon_setting(&provenance, &decision.to_string())?;
        }
        let result = json!({"project_id":project,"scope":scope,"changed":changed,"deduplicated":false,"provenance":decision});
        self.set_daemon_setting(&receipt, &result.to_string())?;
        tx.commit()?;
        Ok(if caller.is_some() {
            compact_receipt(result)
        } else {
            result
        })
    }
}

fn manager_project(tx: &Transaction<'_>, caller: Uuid, target: Option<Uuid>) -> Result<Uuid> {
    let own = Store::resolve_agent_issue_coordinator_authority_tx(tx, caller)?.project_id;
    if target.is_some_and(|id| id != own) {
        return Err(invalid("dispatch_scope_own_project_only"));
    }
    Ok(own)
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn scope_edit_receipts_are_bounded_and_get_retains_members_9327() {
        use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
        use rsi_common::harness_manager_v2::{
            ConfigureHarnessManagerPolicyRequestV2, ManagerCapabilityV2, ManagerOperatingModeV2,
            ManagerPolicyV2,
        };
        use rsi_common::types::{SessionKind, SessionStatus};

        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&rsi_common::types::Project {
                id: project,
                name: "Dispatch scope receipt fixture".into(),
                path: None,
                description: None,
                color: rsi_common::types::Project::DEFAULT_COLOR.into(),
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
                    capabilities: vec![
                        ManagerCapabilityV2::WorkPlan,
                        ManagerCapabilityV2::IssueCoordinate,
                    ],
                    ..Default::default()
                },
            })
            .unwrap();
        let issues: Vec<_> = (0..301)
            .map(|n| {
                store
                    .create_issue(&rsi_common::types::NewIssue {
                        project_id: project,
                        title: format!("Issue {n}"),
                        body: String::new(),
                        priority: None,
                        labels: vec![],
                        created_by_session_id: None,
                        assignee: None,
                        idea_id: None,
                        source_event_id: None,
                        source_finding_ref: None,
                    })
                    .unwrap()
                    .id
            })
            .collect();
        let call = |params| {
            store.dispatch_scope_control(Some(seat.id), serde_json::from_value(params).unwrap())
        };
        let set = json!({"action":"set","project_id":project,"initiative_ids":[],"issue_ids":issues[..300],"idempotency_key":"set"});
        let add = json!({"action":"add","project_id":project,"issue_id":issues[300],"idempotency_key":"add"});
        let remove = json!({"action":"remove","project_id":project,"issue_id":issues[300],"idempotency_key":"remove"});
        for (request, before, after) in [
            (set.clone(), 0, 300),
            (add.clone(), 300, 301),
            (remove.clone(), 301, 300),
        ] {
            let receipt = call(request.clone()).unwrap();
            assert!(serde_json::to_vec(&receipt).unwrap().len() < 2048);
            assert_eq!(receipt["changed"], true);
            assert_eq!(receipt["provenance"]["previous"]["issue_count"], before);
            assert_eq!(receipt["scope"]["issue_count"], after);
            assert_eq!(receipt["scope"]["mode"], "restricted");
            assert_eq!(receipt["scope"]["initiative_ids"], json!([]));
            if request["action"] != "set" {
                assert_eq!(
                    receipt["provenance"]["edit"]["issue_id"],
                    issues[300].to_string()
                );
            }
            let replay = call(request).unwrap();
            assert_eq!(replay["deduplicated"], true);
            assert!(serde_json::to_vec(&replay).unwrap().len() < 2048);
        }
        let get = call(json!({"action":"get","project_id":project})).unwrap();
        let members: BTreeSet<Uuid> =
            serde_json::from_value(get["scope"]["issue_ids"].clone()).unwrap();
        assert_eq!(members, issues[..300].iter().copied().collect());
        let conflict = json!({"action":"set","project_id":project,"initiative_ids":[],"issue_ids":[],"idempotency_key":"set"});
        assert!(
            matches!(call(conflict), Err(DaemonError::InvalidParam(code)) if code == "dispatch_scope_idempotency_conflict")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn operator_scope_writes_replay_without_overwriting_a_later_decision_9014() {
        let store = Store::open_in_memory().unwrap();
        let project = store
            .ensure_home_project(std::path::Path::new("home"))
            .unwrap()
            .id;
        let call =
            |params| store.dispatch_scope_control(None, serde_json::from_value(params).unwrap());
        let set = json!({"action":"set","project_id":project,"initiative_ids":[],"issue_ids":[],"idempotency_key":"restrict"});
        let get = json!({"action":"get","project_id":project});
        assert_eq!(call(get.clone()).unwrap()["scope"]["mode"], "project");
        let saved = call(set.clone()).unwrap();
        let decoded: rsi_common::dispatch_scope::DispatchScopeRead =
            serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(decoded.project_id, project);
        assert_eq!(
            decoded.scope,
            DispatchScope::Restricted {
                initiative_ids: BTreeSet::new(),
                issue_ids: BTreeSet::new(),
            }
        );
        assert_eq!(saved["provenance"]["actor"], "operator");
        assert_eq!(saved["provenance"]["previous"]["mode"], "project");
        assert_eq!(
            call(get.clone()).unwrap()["provenance"]["actor"],
            "operator"
        );
        let clear = |token| json!({"action":"clear","project_id":project,"idempotency_key":token});
        assert!(call(clear("restrict")).is_err());
        let cleared = call(clear("restore")).unwrap();
        assert_eq!(cleared["provenance"]["previous"], saved["scope"]);
        let decoded: rsi_common::dispatch_scope::DispatchScopeRead =
            serde_json::from_value(cleared).unwrap();
        assert_eq!(decoded.scope, DispatchScope::Project {});
        for (request, expected) in [
            (set, saved["scope"].clone()),
            (clear("restore"), json!({"mode":"project"})),
        ] {
            let replay = call(request).unwrap();
            assert_eq!(replay["deduplicated"], true);
            let decoded: rsi_common::dispatch_scope::DispatchScopeRead =
                serde_json::from_value(replay).unwrap();
            assert_eq!(serde_json::to_value(decoded.scope).unwrap(), expected);
        }
        assert_eq!(call(get).unwrap()["scope"]["mode"], "project");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn explicit_scope_edits_keep_other_members_and_replay_without_reapplying_9044() {
        use rsi_common::types::Project;

        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: "Dispatch scope fixture".into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let issue = |title: &str| {
            store
                .create_issue(&rsi_common::types::NewIssue {
                    project_id: project,
                    title: title.into(),
                    body: String::new(),
                    priority: None,
                    labels: vec![],
                    created_by_session_id: None,
                    assignee: None,
                    idea_id: None,
                    source_event_id: None,
                    source_finding_ref: None,
                })
                .unwrap()
        };
        let existing = issue("Existing member");
        let followup = issue("Maintenance follow-up");
        let call =
            |params| store.dispatch_scope_control(None, serde_json::from_value(params).unwrap());
        let edit = |action: &str, issue_id, token: &str| json!({"action":action,"project_id":project,"issue_id":issue_id,"idempotency_key":token});
        let add = edit("add", followup.id, "admit");
        assert!(
            matches!(call(add.clone()), Err(DaemonError::InvalidParam(code)) if code == "dispatch_scope_not_restricted")
        );
        call(json!({"action":"set","project_id":project,"initiative_ids":[],"issue_ids":[existing.id],"idempotency_key":"restrict"})).unwrap();
        assert!(
            matches!(call(edit("add", Uuid::new_v4(), "unknown")), Err(DaemonError::InvalidParam(code)) if code == "dispatch_scope_unknown_issue")
        );
        let mut saved = call(add.clone()).unwrap();
        assert_eq!(saved["changed"], true);
        assert_eq!(
            saved["provenance"]["edit"],
            json!({"action":"add","issue_id":followup.id})
        );
        assert_eq!(
            DispatchPolicy::load(&store, project).refusal(&followup),
            None
        );
        assert_eq!(
            call(edit("add", followup.id, "already-named")).unwrap()["changed"],
            false
        );
        assert!(
            matches!(call(edit("remove", followup.id, "admit")), Err(DaemonError::InvalidParam(code)) if code == "dispatch_scope_idempotency_conflict")
        );
        let remove = edit("remove", followup.id, "revoke");
        assert_eq!(
            call(remove.clone()).unwrap()["scope"],
            json!({"mode":"restricted","initiative_ids":[],"issue_ids":[existing.id]})
        );
        saved["deduplicated"] = json!(true);
        assert_eq!(call(add).unwrap(), saved);
        let policy = DispatchPolicy::load(&store, project);
        assert_eq!(policy.refusal(&existing), None);
        assert_eq!(policy.refusal(&followup), Some("outside_dispatch_scope"));
        call(edit("add", followup.id, "admit-again")).unwrap();
        assert_eq!(call(remove).unwrap()["deduplicated"], true);
        assert_eq!(
            DispatchPolicy::load(&store, project).refusal(&followup),
            None
        );
    }
}
