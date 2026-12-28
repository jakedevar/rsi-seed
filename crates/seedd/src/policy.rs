//! #9603: Protected `seedd` integration for the `P4` / `D3c` constrained turn-policy
//! subprocess (`SeedPolicySnapshotV1 -> SeedPolicyPlanV1`) and `P6` tail composition.
//!
//! Included from `crates/seedd/src/launch.rs` via `#[path = "policy.rs"] mod policy;`
//! to keep `crates/seedd/src/main.rs` untouched.

use std::path::Path;
use std::sync::Arc;

use rsi_common::claude_catalog::CLAUDE_MODEL_MENU;
use rsi_common::model_utils::{
    id_pinned_effort, known_effort_ladder, session_switch_effort_levels,
};
use rsi_common::provider_profile::{AWS_ONLY_MODELS, ProviderProfile};
use rsi_common::seed_memory::{SeedMemoryRecallParams, SeedSessionLaunchProvenance};
use rsi_common::seed_policy::{
    ERR_POLICY_EXECUTION_FAILED, ERR_POLICY_PLAN_INVALID, SEED_POLICY_FAILURE_DETAIL_MAX_BYTES,
    SEED_POLICY_FAILURE_METADATA_KEY, SeedPolicySnapshotV1, ValidatedSeedPolicyPlan,
    compose_policy_tail_prompt,
};
use rsi_common::types::{ConversationEvent, EventType, SessionProvider};
use rsid_core::error::{DaemonError, Result};
use rsid_ops::seed_instructions::load_effective_instructions;
use rsid_ops::seed_policy_runner::{SeedPolicyRunError, prepare_turn_policy};
use rsid_providers::claude::LaunchConfig;
use rsid_providers::launch_defaults::provider_effective_model;
use rsid_store::config::RuntimeConfig;
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::launch::refusal;
use crate::model_control::admission_model;

/// #9668: Source of `(model_pinned_by_operator, effort_pinned_by_operator)` resolved
/// inside [`evaluate_turn_policy`] only after `prepare_turn_policy` returns `Some(_)`.
pub(super) enum TurnPolicyPinSource {
    Explicit {
        model_pinned: bool,
        effort_pinned: bool,
    },
    DurableOrLegacyFallback,
}

/// #9603: Turn inputs used to build the credential-free [`SeedPolicySnapshotV1`].
pub(super) struct TurnPolicyInput<'a> {
    pub session_id: Uuid,
    pub fallback_project_id: Option<Uuid>,
    pub use_immutable_provenance_for_snapshot: bool,
    /// The workspace of a launch, which has no provenance row yet. A resumed
    /// turn passes `None` and reads it from provenance.
    pub launch_working_dir: Option<&'a Path>,
    pub turn_number: u32,
    pub is_resume: bool,
    pub provider: SessionProvider,
    pub requested_model: Option<String>,
    pub requested_effort: Option<String>,
    pub pin_source: TurnPolicyPinSource,
    pub query: &'a str,
}

fn resolve_durable_pins(
    provenance: Option<&SeedSessionLaunchProvenance>,
    session_model: Option<&str>,
    session_effort: Option<&str>,
) -> Result<(bool, bool)> {
    match provenance.map(|row| (row.model_pinned_by_operator, row.effort_pinned_by_operator)) {
        Some((Some(model_pinned), Some(effort_pinned))) => Ok((model_pinned, effort_pinned)),
        None | Some((None, None)) => Ok((
            session_model.map(str::trim).is_some_and(|s| !s.is_empty()),
            session_effort.map(str::trim).is_some_and(|s| !s.is_empty()),
        )),
        Some((model_pinned, effort_pinned)) => Err(DaemonError::Store(format!(
            "malformed seed_session_launch_provenance row with mixed NULL operator pin flags (model_pinned_by_operator={model_pinned:?}, effort_pinned_by_operator={effort_pinned:?})"
        ))),
    }
}

/// #9603: Validated policy plan plus resolved immutable launch project ID and pin flags.
pub(super) struct EvaluatedTurnPolicy {
    pub plan: ValidatedSeedPolicyPlan,
    pub launch_project_id: Option<Uuid>,
    pub model_pinned_by_operator: bool,
    pub effort_pinned_by_operator: bool,
    /// #9679: the recall the plan asked for, read before any of it is applied.
    recalled: Option<String>,
    /// #9679: set when [`apply_plan_model_and_effort`] replaced the field.
    model_changed: bool,
    effort_changed: bool,
}

impl EvaluatedTurnPolicy {
    /// #9679: the fields of the turn the plan changed, in the daemon's words.
    fn changed(&self) -> String {
        let names: Vec<&str> = [
            (self.model_changed, "model"),
            (self.effort_changed, "effort"),
            (self.recalled.is_some(), "recall"),
            (self.plan.tail_guidance().is_some(), "tail_guidance"),
        ]
        .into_iter()
        .filter_map(|(changed, name)| changed.then_some(name))
        .collect();
        if names.is_empty() {
            return "nothing".into();
        }
        names.join(",")
    }
}

/// #9679: why the policy of one turn was dropped; the turn runs without it.
/// Dropping the value writes its one daemon log line, on every path, after
/// [`record_policy_failure`] has had its chance to put it on the session.
pub(super) struct PolicyFailure {
    session_id: Uuid,
    code: &'static str,
    /// Daemon-authored cause and safe facts: never a byte the policy wrote,
    /// of the query or of a name the policy chose.
    detail: String,
    /// The store refused the event. Its error can hold any text, so the log
    /// line says only that this happened.
    event_lost: bool,
}

impl PolicyFailure {
    fn new(session_id: Uuid, code: &'static str, cause: &str) -> Self {
        let mut detail: String = cause
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let mut end = detail.len().min(SEED_POLICY_FAILURE_DETAIL_MAX_BYTES);
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
        Self {
            session_id,
            code,
            detail,
            event_lost: false,
        }
    }
}

impl Drop for PolicyFailure {
    fn drop(&mut self) {
        let Self {
            session_id,
            code,
            detail,
            event_lost,
        } = self;
        if *event_lost {
            tracing::error!(
                %session_id, code = *code, %detail,
                "turn policy failed; running the plain turn; its event was not recorded"
            );
        } else {
            tracing::warn!(%session_id, code = *code, %detail, "turn policy failed; running the plain turn");
        }
    }
}

/// #9679: drop a plan whose model or effort admission refused, and record it
/// before the plain choice is tried.
pub(super) async fn refused_at_admission(
    daemon: &Daemon,
    session_id: Uuid,
    is_resume: bool,
) -> TurnPolicy {
    let failure = PolicyFailure::new(
        session_id,
        ERR_POLICY_PLAN_INVALID,
        "the plan's model or effort was refused at admission",
    );
    (
        None,
        record_on_resume(daemon, Some(failure), is_resume).await,
    )
}

/// #9679: a resumed session takes the record at once, whatever then happens to
/// the plain turn. A launch gets the failure back to record once its row
/// exists; one that is refused first leaves only the log line.
async fn record_on_resume(
    daemon: &Daemon,
    failure: Option<PolicyFailure>,
    is_resume: bool,
) -> Option<PolicyFailure> {
    if !is_resume {
        return failure;
    }
    record_policy_failure(daemon, failure).await;
    None
}

/// #9679: at most one of the two is set. Neither means there is no policy, or
/// its failure is already on the existing session.
pub(super) type TurnPolicy = (Option<EvaluatedTurnPolicy>, Option<PolicyFailure>);

fn dropped(session_id: Uuid, code: &'static str, cause: &str) -> TurnPolicy {
    (None, Some(PolicyFailure::new(session_id, code, cause)))
}

/// #9679: only tampering refuses a turn.
fn drop_failed_policy(session_id: Uuid, error: &SeedPolicyRunError) -> Result<TurnPolicy> {
    if matches!(error, SeedPolicyRunError::IntegrityRefused(_)) {
        // #9621: Pass unprefixed detail so refusal() formats "{code}: {detail}" once.
        return Err(refusal(error.code(), error.detail()));
    }
    Ok(dropped(session_id, error.code(), &error.recorded_cause()))
}

/// #9603: Evaluate `<daemon.home>/grown/policy` for one turn before provider spawn.
///
/// Returns an empty [`TurnPolicy`] immediately (zero store reads, zero
/// grown-instruction reads, zero subprocess spawn) whenever
/// `<daemon.home>/grown/policy` or `manifest.json` is absent or `enabled == false`.
///
/// #9679: an integrity failure is a typed refusal before provider spawn. Every
/// other failure drops the whole plan, see [`record_on_resume`] for its record.
pub(super) async fn evaluate_turn_policy(
    daemon: &Arc<Daemon>,
    input: TurnPolicyInput<'_>,
) -> Result<TurnPolicy> {
    let is_resume = input.is_resume;
    let (evaluated, failure) = judge_turn_policy(daemon, input).await?;
    let failure = record_on_resume(daemon, failure, is_resume).await;
    Ok((evaluated, failure))
}

/// What the store and the grown instructions say about a turn, read only for an
/// installed policy.
struct TurnFacts {
    launch_project_id: Option<Uuid>,
    model_pinned_by_operator: bool,
    effort_pinned_by_operator: bool,
    grown_instructions_digest: Option<String>,
}

/// #9679: a read that fails here is one only the policy needs, so it drops the
/// plan and never guesses a pin. The error is the cause to record.
async fn turn_facts(
    daemon: &Daemon,
    input: &TurnPolicyInput<'_>,
) -> std::result::Result<TurnFacts, &'static str> {
    let session_id = input.session_id;
    let durable_pins = matches!(
        input.pin_source,
        TurnPolicyPinSource::DurableOrLegacyFallback
    );
    let provenance = if input.use_immutable_provenance_for_snapshot || durable_pins {
        daemon
            .read(move |store| store.get_session_launch_provenance(session_id))
            .await
            .map_err(|_| "launch provenance could not be read")?
    } else {
        None
    };

    let launch_project_id = if input.use_immutable_provenance_for_snapshot {
        provenance
            .as_ref()
            .map_or(input.fallback_project_id, |row| row.launch_project_id)
    } else {
        input.fallback_project_id
    };

    let (model_pinned_by_operator, effort_pinned_by_operator) = match input.pin_source {
        TurnPolicyPinSource::Explicit {
            model_pinned,
            effort_pinned,
        } => (model_pinned, effort_pinned),
        TurnPolicyPinSource::DurableOrLegacyFallback => resolve_durable_pins(
            provenance.as_ref(),
            input.requested_model.as_deref(),
            input.requested_effort.as_deref(),
        )
        .map_err(|_| "operator pins could not be read")?,
    };

    let home = daemon.home.clone();
    let grown_instructions_digest =
        tokio::task::spawn_blocking(move || load_effective_instructions(&home, launch_project_id))
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .ok_or("grown instructions could not be read")?
            .map(|effective| effective.digest);

    Ok(TurnFacts {
        launch_project_id,
        model_pinned_by_operator,
        effort_pinned_by_operator,
        grown_instructions_digest,
    })
}

async fn judge_turn_policy(daemon: &Arc<Daemon>, input: TurnPolicyInput<'_>) -> Result<TurnPolicy> {
    let session_id = input.session_id;
    let home = daemon.home.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_turn_policy(&home))
        .await
        .map_err(|error| DaemonError::Process(format!("policy prepare task: {error}")))?;

    let prepared = match prepared {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return Ok((None, None)),
        Err(error) => return drop_failed_policy(session_id, &error),
    };

    let facts = match turn_facts(daemon, &input).await {
        Ok(facts) => facts,
        Err(cause) => return Ok(dropped(session_id, ERR_POLICY_EXECUTION_FAILED, cause)),
    };

    let snapshot = SeedPolicySnapshotV1::new(
        session_id,
        facts.launch_project_id,
        input.turn_number,
        input.is_resume,
        input.provider,
        input.requested_model.clone(),
        input.requested_effort.clone(),
        facts.model_pinned_by_operator,
        facts.effort_pinned_by_operator,
        facts.grown_instructions_digest.clone(),
        input.query,
    );

    let plan = tokio::task::spawn_blocking(move || prepared.execute(&snapshot)).await;
    let plan = match plan {
        Ok(Ok(plan)) => plan,
        Ok(Err(error)) => return drop_failed_policy(session_id, &error),
        Err(_) => {
            return Ok(dropped(
                session_id,
                ERR_POLICY_EXECUTION_FAILED,
                "the policy task failed",
            ));
        }
    };

    let mut evaluated = EvaluatedTurnPolicy {
        plan,
        launch_project_id: facts.launch_project_id,
        model_pinned_by_operator: facts.model_pinned_by_operator,
        effort_pinned_by_operator: facts.effort_pinned_by_operator,
        recalled: None,
        model_changed: false,
        effort_changed: false,
    };
    if let Some(cause) = denied_choice(
        &daemon.runtime,
        input.provider,
        input.requested_model.as_deref(),
        input.requested_effort.as_deref(),
        &evaluated,
    ) {
        return Ok(dropped(session_id, ERR_POLICY_PLAN_INVALID, cause));
    }
    let workspace = input.launch_working_dir;
    let recalled = recall(daemon, session_id, workspace, &evaluated).await;
    match recalled {
        Ok(recalled) => evaluated.recalled = recalled,
        // The store's own refusals are structured; anything else is a fault.
        Err(DaemonError::StructuredRpc { .. }) => {
            return Ok(dropped(
                session_id,
                ERR_POLICY_PLAN_INVALID,
                "memory recall is not available to this session",
            ));
        }
        Err(_) => {
            return Ok(dropped(
                session_id,
                ERR_POLICY_EXECUTION_FAILED,
                "memory recall could not be read",
            ));
        }
    }

    Ok((Some(evaluated), None))
}

/// #9603: Execute bounded `D2` recall (if requested) strictly through the
/// store's immutable launch provenance for `session_id`. #9679: a launch has no
/// provenance row yet, so it passes the workspace that row will hold.
async fn recall(
    daemon: &Daemon,
    session_id: Uuid,
    launch_working_dir: Option<&Path>,
    evaluated: &EvaluatedTurnPolicy,
) -> Result<Option<String>> {
    let plan = &evaluated.plan;
    let launch_project_id = evaluated.launch_project_id;
    if !plan.requests_recall()
        || (launch_project_id.is_none() && plan.include_personal_recall() == Some(false))
    {
        return Ok(None);
    }
    let params = SeedMemoryRecallParams {
        query: plan.recall_query().map(str::to_string),
        // #9603: Never accept a policy-supplied project scope; always derive the
        // #9603: project strictly from immutable `seed_session_launch_provenance`.
        scope: None,
        session_id: Some(session_id),
        include_personal: plan.include_personal_recall(),
        kinds: None,
        limit: plan.recall_limit(),
        max_bytes: None,
    };
    let workspace = launch_working_dir.map(|dir| dir.to_string_lossy().into_owned());
    let recall = daemon
        .read(move |store| match workspace {
            Some(dir) => store.seed_memory_recall_at_launch(&params, launch_project_id, &dir),
            None => store.seed_memory_recall(&params),
        })
        .await?;
    Ok((!recall.items.is_empty()).then_some(recall.rendered))
}

fn is_valid_model_for_provider(
    runtime: &RuntimeConfig,
    provider: SessionProvider,
    model: &str,
) -> bool {
    let in_catalog = match provider {
        SessionProvider::Claude => {
            let menu = match runtime.provider_profile() {
                ProviderProfile::All => CLAUDE_MODEL_MENU,
                ProviderProfile::AwsOnly => AWS_ONLY_MODELS,
            };
            menu.iter().any(|&(id, _)| id == model)
        }
        SessionProvider::Codex => rsid_providers::codex::codex_fallback_models()
            .iter()
            .any(|(id, _)| id == model),
        SessionProvider::Harness => {
            rsid_providers::harness_loop::approved_models()
                .iter()
                .any(|(id, _)| id == model)
                && rsid_providers::harness_loop::launch_refusal(runtime, Some(model)).is_none()
        }
        SessionProvider::Antigravity => rsid_providers::agy::fallback_models()
            .iter()
            .any(|(id, _)| id == model),
        _ => false,
    };
    if !in_catalog {
        return false;
    }
    let effective = provider_effective_model(provider, Some(model));
    runtime
        .launch_model_refusal(provider, effective.as_deref())
        .is_none()
}

fn is_valid_effort_for_provider(
    provider: SessionProvider,
    model: Option<&str>,
    effort_lower: &str,
) -> bool {
    let provider_supports =
        session_switch_effort_levels(provider).is_some_and(|levels| levels.contains(&effort_lower));
    if !provider_supports {
        return false;
    }
    if let Some(pin) = model.and_then(|id| id_pinned_effort(provider, id))
        && pin != effort_lower
    {
        return false;
    }
    model
        .and_then(known_effort_ladder)
        .is_none_or(|levels| levels.contains(&effort_lower))
}

/// #9679: the model or effort a plan may not have on this turn, if any.
/// `validate_policy_plan` already refused any change to a pinned field.
fn denied_choice(
    runtime: &RuntimeConfig,
    provider: SessionProvider,
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    evaluated: &EvaluatedTurnPolicy,
) -> Option<&'static str> {
    let recommended = evaluated.plan.recommended_model();
    if let Some(model) = recommended
        && !is_valid_model_for_provider(runtime, provider, model)
    {
        return Some("recommended_model is not offered by the provider");
    }
    // A pinned effort stays, so a new model has to support it.
    let kept_effort =
        requested_effort.filter(|_| recommended.is_some() && evaluated.effort_pinned_by_operator);
    let effort = evaluated.plan.recommended_effort().or(kept_effort)?;
    let model = admission_model(provider, recommended.or(requested_model));
    let normalized = effort.trim().to_ascii_lowercase();
    if is_valid_effort_for_provider(provider, model.as_deref(), &normalized) {
        return None;
    }
    Some(
        if kept_effort.is_some() && evaluated.plan.recommended_effort().is_none() {
            "recommended_model does not support the pinned effort"
        } else {
            "recommended_effort is not supported by the model of this turn"
        },
    )
}

/// #9679: put one `System` event naming the dropped policy's cause on the
/// session and return its sequence, or 0 when there is nothing to record. A
/// failed write never stops the turn; the failure's one log line says so.
pub(super) async fn record_policy_failure(daemon: &Daemon, failure: Option<PolicyFailure>) -> i32 {
    let Some(mut failure) = failure else {
        return 0;
    };
    let session_id = failure.session_id;
    let (code, detail) = (failure.code, failure.detail.as_str());
    let content = format!("turn policy not applied: {code}: {detail}");
    let metadata = serde_json::json!({
        SEED_POLICY_FAILURE_METADATA_KEY: { "code": code, "detail": detail }
    });
    let written = record_system_event(daemon, session_id, &content, Some(metadata)).await;
    written.unwrap_or_else(|_| {
        failure.event_lost = true;
        0
    })
}

/// Put one `System` event on a session whose turn has not started and return
/// its sequence.
pub(super) async fn record_system_event(
    daemon: &Daemon,
    session_id: Uuid,
    content: &str,
    metadata: Option<serde_json::Value>,
) -> Result<i32> {
    let mut event = ConversationEvent {
        id: 0,
        session_id,
        sequence: 0,
        event_type: EventType::System,
        role: None,
        content: format!("[{}] {content}", rsi_common::identity::DAEMON_BINARY),
        tool_name: None,
        tool_input: None,
        created_at: chrono::Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: metadata.map(Box::new),
    };
    daemon
        .write(move |store| {
            event.sequence = store.session_resume_summary(session_id)?.0;
            store.insert_event(&event)?;
            Ok(event.sequence)
        })
        .await
}

/// #9679: the model and effort a turn had before its plan changed them.
pub(super) type PlainChoice = (Option<String>, Option<String>);

/// #9603: Apply the unpinned `recommended_model` / `recommended_effort` of a plan
/// [`evaluate_turn_policy`] accepted, and return what it replaced, if anything.
pub(super) fn apply_plan_model_and_effort(
    provider: SessionProvider,
    config: &mut LaunchConfig,
    evaluated: &mut EvaluatedTurnPolicy,
) -> Option<PlainChoice> {
    let plain = (config.model.clone(), config.effort.clone());
    let plan = &evaluated.plan;
    let mut model_changed = false;
    if !evaluated.model_pinned_by_operator
        && let Some(model) = plan.recommended_model()
    {
        model_changed = config.model.as_deref() != Some(model);
        config.model = Some(model.to_string());
    }

    if !evaluated.effort_pinned_by_operator {
        if let Some(raw_effort) = plan.recommended_effort() {
            config.effort = Some(raw_effort.trim().to_ascii_lowercase());
        } else if model_changed
            && config.effort.as_deref().is_some_and(|existing| {
                !is_valid_effort_for_provider(
                    provider,
                    config.model.as_deref(),
                    &existing.trim().to_ascii_lowercase(),
                )
            })
        {
            // #9603: Clear stale prior-turn unpinned effort if incompatible with the newly
            // #9603: recommended model so `resolve_turn_choice` selects its safe default.
            config.effort = None;
        }
    }
    evaluated.model_changed = plain.0 != config.model;
    evaluated.effort_changed = plain.1 != config.effort;
    (evaluated.model_changed || evaluated.effort_changed).then_some(plain)
}

/// #9603: Append recall and optional `tail_guidance` of an admitted plan as a
/// clearly delimited tail block after `original_query`.
///
/// The static system prompt and `<seed_home>/grown/instructions` (`P6` prefix) are
/// never modified, and callers keep `original_query` untouched for `sessions.query`,
/// `conversation_events`, and durable continuation retry fingerprints.
pub(super) fn compose_provider_query(
    session_id: Uuid,
    original_query: &str,
    evaluated: &EvaluatedTurnPolicy,
) -> String {
    // #9679: logged here, once the plan is kept, so a dropped one logs nothing.
    tracing::info!(%session_id, changed = %evaluated.changed(), "turn policy applied");
    compose_policy_tail_prompt(
        original_query,
        evaluated.recalled.as_deref(),
        evaluated.plan.tail_guidance(),
    )
}
