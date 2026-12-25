use serde_json::Value;

/// Work keys the topology executor creates for its review nodes
/// (`topology_review_work_key`).
const TOPOLOGY_WORK_KEY_PREFIX: &str = "topology:";

fn intent_block_reason_is_immediate(reason: Option<&str>) -> bool {
    let Some(reason) = reason else {
        return false;
    };
    matches!(
        reason,
        "pending_operator_decision" | "pending_manager_decision" | "work_plan_required"
    ) || reason.contains("manager_v2_intent_recovery_budget_exhausted")
}

/// Whether a (non-coalesced) intent payload is a `blocked` state that is
/// debounced rather than an immediate wake. A pending operator decision and a
/// missing work plan are actionable at once and independent of node turnover.
pub fn intent_block_is_debounced(kind: &str, payload: &Value) -> bool {
    kind == "intent"
        && payload["state"] == "blocked"
        && !intent_block_reason_is_immediate(payload["reason"].as_str())
}

/// Whether a pending notice is a versioned `work` / `intent` ledger record,
/// where only the latest version of a subject matters (#309).
pub fn is_versioned_ledger_notice(kind: &str, state_json: &str) -> bool {
    kind == "ledger_change"
        && serde_json::from_str::<Value>(state_json)
            .ok()
            .is_some_and(|state| matches!(state["record_kind"].as_str(), Some("work" | "intent")))
}

/// Whether a work/intent ledger record's new version needs no manager
/// decision (#2506): its payload equals the previous version's (a version bump
/// of an unchanged state), or it is an executor-owned topology review Work row
/// (`topology:<execution>:<node>`) that carries no acceptance or integration
/// (the manager acts on the `review:` notices, never on that bookkeeping row).
/// The daemon's own integration or retirement of such a row, and an intent
/// bump that keeps a `complete` Epic `complete` (#2620), are bookkeeping too.
/// Such a notice is recorded and readable in the inbox but marked
/// `coalesced`, which `ROUTINE_NOTICE_PREDICATE` treats as non-waking.
pub fn ledger_notice_is_bookkeeping(
    kind: &str,
    key: &str,
    payload: &Value,
    archived: bool,
    previous: Option<&Value>,
    daemon_authored: bool,
) -> bool {
    match kind {
        "work" | "intent" => {
            if previous.is_some_and(|prior| {
                prior == payload
                    || (kind == "intent"
                        && without_volatile_intent_fields(prior)
                            == without_volatile_intent_fields(payload))
            }) {
                return true;
            }
            // #2620: an intent bump that leaves a `complete` Epic `complete`
            // (same reason) is routine: the topology backfill and every
            // post-review landing re-version the intent with nothing to do.
            // A change of state (for example `complete` -> `blocked`) is not.
            if kind == "intent"
                && let Some(prior) = previous
                && prior["state"] == "complete"
                && payload["state"] == "complete"
                && prior["reason"] == payload["reason"]
            {
                return true;
            }
            // #1318: an unchanged persisted manager pause re-versions as
            // volatile fields move; the manager was told once.
            if previous.is_some_and(|prior| manager_paused_is_repeat(kind, payload, prior)) {
                return true;
            }
            if kind != "work" || !key.starts_with(TOPOLOGY_WORK_KEY_PREFIX) {
                return false;
            }
            // #2620: the executor's own retirement (archived row) or
            // integration (no actor session: the daemon wrote it) of a
            // topology review row reaches the manager once, through the
            // execution's settled wake.
            if archived || (daemon_authored && !payload["integration"].is_null()) {
                return true;
            }
            ["integration", "acceptance", "pending_acceptance"]
                .iter()
                .all(|field| payload[*field].is_null())
        }
        _ => false,
    }
}

/// The sorted request ids of an intent payload's `overdue_requests` (#3209).
pub fn intent_overdue_ids(payload: &Value) -> Vec<String> {
    let mut ids = payload["overdue_requests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|request| request["request_id"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

/// An intent payload without the fields that change on every worker start or
/// stop and every work row re-version (#2533): the live `active_session_ids`
/// and each `work_versions` entry's `version`. Two payloads equal after this
/// differ in no manager-visible state.
fn without_volatile_intent_fields(payload: &Value) -> Value {
    let mut payload = payload.clone();
    if let Some(object) = payload.as_object_mut() {
        object.remove("active_session_ids");
        if let Some(Value::Array(versions)) = object.get_mut("work_versions") {
            for entry in versions {
                if let Some(entry) = entry.as_object_mut() {
                    entry.remove("version");
                }
            }
        }
    }
    payload
}

/// #1318: whether an intent record is an unchanged `manager_paused` intent: the
/// previous version was already `manager_paused` and no field the manager acts
/// on differs (pause state and reason, lead, unfinished work, operating mode,
/// overdue requests). Volatile fields (`work_versions`, the pause record
/// version, historical uncertainties) re-version the row without telling the
/// manager anything new, so the bump is bookkeeping. A changed acting field, or
/// any other state, is not a repeat and still notifies.
fn manager_paused_is_repeat(kind: &str, payload: &Value, prior: &Value) -> bool {
    kind == "intent"
        && payload["state"] == "manager_paused"
        && prior["state"] == "manager_paused"
        && [
            "reason",
            "epic_id",
            "lead_session_id",
            "unfinished_count",
            "manager_paused",
            "mode",
        ]
        .iter()
        .all(|field| prior[*field] == payload[*field])
        && intent_overdue_ids(prior) == intent_overdue_ids(payload)
}

/// #267: whether an intent record is the same already-reported stale lead as
/// the nearest earlier non-`worker` version. A worker start or stop flips the
/// Epic intent `stale_lead` <-> `worker`; the stale lead itself (the lead, its
/// reason, its last activity and the seat appointment it predates) and any
/// overdue request are unchanged, so the return to `stale_lead` is a repeat of
/// what the manager was told. A new stale lead, a changed reason or an overdue
/// request differs and still wakes (a pause or any other state is not
/// `stale_lead` and never reaches this rule).
pub fn stale_lead_is_repeat(kind: &str, payload: &Value, reported: &Value) -> bool {
    if kind != "intent" || payload["state"] != "stale_lead" {
        return false;
    }
    reported["state"] == "stale_lead"
        && [
            "lead_session_id",
            "reason",
            "lead_last_activity_at",
            "seat_appointed_at",
        ]
        .iter()
        .all(|field| reported[*field] == payload[*field])
        && reported["overdue_requests"] == payload["overdue_requests"]
}

pub fn blocked_refusal_parts(payload: &Value) -> Option<(Value, Value)> {
    if payload["state"] != "blocked" {
        return None;
    }
    let normalized = without_volatile_intent_fields(payload);
    let mut context = normalized.clone();
    if let Some(object) = context.as_object_mut() {
        object.remove("reason");
    }
    Some((context, normalized))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn coalesces_intent_bookkeeping_and_surfaces_changed_overdue_requests() {
        let previous = json!({
            "state": "manager_paused",
            "active_session_ids": [],
            "work_versions": [{"key": "work", "version": 1}],
            "overdue_requests": [{"request_id": "request-a"}],
        });
        let mut current = previous.clone();
        current["active_session_ids"] = json!(["worker"]);
        current["work_versions"][0]["version"] = json!(2);

        assert!(ledger_notice_is_bookkeeping(
            "intent",
            "epic",
            &current,
            false,
            Some(&previous),
            false,
        ));

        current["overdue_requests"] = json!([{"request_id": "request-b"}]);
        assert!(!ledger_notice_is_bookkeeping(
            "intent",
            "epic",
            &current,
            false,
            Some(&previous),
            false,
        ));
    }
}
