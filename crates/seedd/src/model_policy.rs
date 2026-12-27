//! Operator edits use the same store transaction and counters as launch admission.
use std::collections::HashSet;
use std::fmt::Display;
use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use rsi_common::model_control::{
    BudgetScopeKind, ModelBudgetPolicy, ModelControlPolicyUpdateReport,
    ORCHESTRATION_MAX_CHILD_EFFORT_CHOICES, effort_ceiling_rank,
};
use rsi_common::rpc::UpdateModelControlPolicyParams;
use rsi_common::types::SessionProvider;
use rsid_core::error::{DaemonError, Result};
use rsid_store::bus::DaemonEvent;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::launch::refusal;

fn invalid(detail: impl Display) -> DaemonError {
    refusal("invalid_model_control_policy", detail.to_string())
}

// The shared wire types accept extra fields on reads. On a write every
// supplied field must exist in the typed representation, including nulls.
fn check_fields(raw: &Value, typed: &Value) -> Result<()> {
    let fields = raw
        .as_object()
        .ok_or_else(|| invalid("expected an object"))?;
    for (key, value) in fields {
        if typed.get(key).is_none() {
            return Err(invalid(format!("unsupported field {key}")));
        }
        // The store binds unsigned limits to SQLite signed integers.
        if value.is_u64() && value.as_i64().is_none() {
            return Err(invalid(format!("{key} exceeds the signed storage range")));
        }
    }
    Ok(())
}

fn scope_id(policy: &ModelBudgetPolicy) -> Result<&str> {
    use BudgetScopeKind::*;
    let id = policy.scope_id.as_deref();
    if policy.scope_kind == Global && matches!(id, None | Some("global")) {
        return Ok("global");
    }
    let id = id.unwrap_or_default();
    let valid = match policy.scope_kind {
        Global => false,
        Provider => SessionProvider::CANONICAL_NAMES
            .iter()
            .any(|name| name.to_ascii_lowercase() == id),
        Subsystem => matches!(id, "foreground" | "background"),
        Session | Tree | Project | Workflow | ScheduledJob | Retry => {
            Uuid::parse_str(id).is_ok_and(|uuid| !uuid.is_nil() && uuid.to_string() == id)
        }
        Operator | IssueTracker | RecursiveGraph => {
            !id.is_empty()
                && id == id.trim()
                && id != "__all__"
                && !id.chars().any(char::is_control)
        }
    };
    if !valid {
        return Err(invalid(format!(
            "invalid scope_id for {:?}",
            policy.scope_kind
        )));
    }
    Ok(id)
}

fn validate_limits(policy: &ModelBudgetPolicy) -> Result<()> {
    use BudgetScopeKind::*;
    if policy.max_retries.is_some() && policy.scope_kind != Retry {
        return Err(invalid("max_retries requires retry scope"));
    }
    if policy
        .effort
        .as_deref()
        .is_some_and(|level| effort_ceiling_rank(level).is_none())
    {
        return Err(invalid("unknown effort"));
    }
    // The store ranks canonical ceilings only. An alias such as ultracode
    // would silently get the lowest rank.
    if let Some(level) = policy.ceiling_effort.as_deref()
        && (effort_ceiling_rank(level).is_none()
            || !ORCHESTRATION_MAX_CHILD_EFFORT_CHOICES.contains(&level))
    {
        return Err(invalid("unknown ceiling_effort"));
    }
    // count_invocations_in_window_tx only counts these scopes and computes
    // a chrono cutoff before querying the ledger.
    match (policy.max_calls_per_window, policy.rate_window_seconds) {
        (None, None) => (),
        (Some(_), Some(seconds)) => {
            if !matches!(policy.scope_kind, Global | Provider | Subsystem | Retry) {
                return Err(invalid("rate window unsupported for this scope"));
            }
            if seconds == 0
                || i64::try_from(seconds)
                    .ok()
                    .and_then(TimeDelta::try_seconds)
                    .and_then(|window| Utc::now().checked_sub_signed(window))
                    .is_none()
            {
                return Err(invalid("invalid rate_window_seconds"));
            }
        }
        _ => {
            return Err(invalid(
                "max_calls_per_window and rate_window_seconds must be set together",
            ));
        }
    }
    Ok(())
}

fn decode(raw: &Value, frame: &str) -> Result<UpdateModelControlPolicyParams> {
    // Decode from the frame after authorization. RpcRequest.params is a Value
    // and has already collapsed repeated JSON keys to their last value.
    #[derive(Deserialize)]
    struct Update {
        params: UpdateModelControlPolicyParams,
    }
    let Update { params } = serde_json::from_str(frame).map_err(invalid)?;
    if params.interrupt_active {
        return Err(invalid("interrupt_active is unsupported; specify false"));
    }
    if !params.circuit_updates.is_empty() {
        return Err(invalid("circuit_updates are unsupported"));
    }
    if params.replace_policies && raw.get("policies").is_none() {
        return Err(invalid("replacement requires an explicit policies list"));
    }
    let typed = serde_json::to_value(&params)?;
    check_fields(raw, &typed)?;
    let mut selectors = HashSet::new();
    for (index, policy) in params.policies.iter().enumerate() {
        check_fields(&raw["policies"][index], &typed["policies"][index])?;
        validate_limits(policy)?;
        let selector = (
            policy.scope_kind,
            scope_id(policy)?,
            policy.purpose,
            policy.model_tier,
            policy.effort.as_deref(),
        );
        if !selectors.insert(selector) {
            return Err(invalid("duplicate budget policy selector"));
        }
    }
    Ok(params)
}

pub async fn update(daemon: &Daemon, raw: &Value, frame: &str) -> Result<Value> {
    let params = decode(raw, frame)?;
    let bus = Arc::clone(&daemon.bus);
    let transition = daemon
        .write(move |store| {
            // Budget forms echo a cached mode. Compare under the same store
            // lock as the write so a stale save or delete cannot undo a stop.
            if (params.replace_policies || !params.policies.is_empty())
                && store.current_model_control_mode()? != params.mode
            {
                return Err(refusal(
                    "model_control_mode_changed",
                    "refresh the budget list before editing; change mode separately",
                ));
            }
            let transition = store
                .apply_model_control_policy_transition(
                    params.mode,
                    params.replace_policies,
                    &params.policies,
                    &params.circuit_updates,
                )
                .map_err(|error| match error {
                    DaemonError::InvalidParam(detail) => invalid(detail),
                    other => other,
                })?;
            if transition.mode_changed {
                bus.publish(DaemonEvent::ModelControlModeChanged {
                    previous_mode: transition.previous_mode,
                    current_mode: transition.current_mode,
                    updated_at: transition.updated_at.clone(),
                });
            }
            Ok(transition)
        })
        .await?;
    Ok(serde_json::to_value(ModelControlPolicyUpdateReport {
        previous_mode: transition.previous_mode,
        current_mode: transition.current_mode,
        updated_at: transition.updated_at,
        live_applied: true,
        restart_required_fields: Vec::new(),
        interrupted_sessions: Vec::new(),
        requested_invocations: Vec::new(),
        cancelled_invocations: Vec::new(),
        skipped_invocations: Vec::new(),
        skipped_details: Vec::new(),
    })?)
}
