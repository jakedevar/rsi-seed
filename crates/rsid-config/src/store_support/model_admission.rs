//! Store-free encodings for the model admission ledger. The store keeps all
//! transactions and gates; these conversions retain its persisted vocabulary.

use rsi_common::model_control::{
    AdmissionStatus, BudgetScopeKind, InvocationForeground, ModelControlMode, ModelInvocationKind,
    ModelInvocationPurpose, ModelInvocationStatus, ModelTier, ModelUsageConfidence, PaidRisk,
};
use rsid_core::error::{DaemonError, Result};

pub fn parse_mode(raw: &str) -> Result<ModelControlMode> {
    match raw {
        "normal" => Ok(ModelControlMode::Normal),
        "pause_background" => Ok(ModelControlMode::PauseBackground),
        "deny_paid" => Ok(ModelControlMode::DenyPaid),
        "local_only" => Ok(ModelControlMode::LocalOnly),
        "stop_all" => Ok(ModelControlMode::StopAll),
        other => Err(DaemonError::Store(format!(
            "invalid model control mode persisted in daemon_settings: {other}"
        ))),
    }
}

pub fn to_mode(value: ModelControlMode) -> &'static str {
    match value {
        ModelControlMode::Normal => "normal",
        ModelControlMode::PauseBackground => "pause_background",
        ModelControlMode::DenyPaid => "deny_paid",
        ModelControlMode::LocalOnly => "local_only",
        ModelControlMode::StopAll => "stop_all",
    }
}

pub fn to_kind(value: ModelInvocationKind) -> &'static str {
    match value {
        ModelInvocationKind::SessionLifecycle => "session_lifecycle",
        ModelInvocationKind::Orchestration => "orchestration",
        ModelInvocationKind::DirectText => "direct_text",
        ModelInvocationKind::Background => "background",
        ModelInvocationKind::Embedding => "embedding",
        ModelInvocationKind::Discovery => "discovery",
        ModelInvocationKind::Queue => "queue",
    }
}

pub fn to_foreground(value: InvocationForeground) -> &'static str {
    match value {
        InvocationForeground::Foreground => "foreground",
        InvocationForeground::Background => "background",
    }
}

pub fn parse_foreground(raw: &str) -> Result<InvocationForeground> {
    match raw {
        "foreground" => Ok(InvocationForeground::Foreground),
        "background" => Ok(InvocationForeground::Background),
        other => Err(DaemonError::Store(format!(
            "invalid foreground value in model_invocations: {other}"
        ))),
    }
}

pub fn parse_kind(raw: &str) -> Result<ModelInvocationKind> {
    match raw {
        "session_lifecycle" => Ok(ModelInvocationKind::SessionLifecycle),
        "orchestration" => Ok(ModelInvocationKind::Orchestration),
        "direct_text" => Ok(ModelInvocationKind::DirectText),
        "background" => Ok(ModelInvocationKind::Background),
        "embedding" => Ok(ModelInvocationKind::Embedding),
        "discovery" => Ok(ModelInvocationKind::Discovery),
        "queue" => Ok(ModelInvocationKind::Queue),
        other => Err(DaemonError::Store(format!(
            "invalid invocation kind in model_invocations: {other}"
        ))),
    }
}

pub fn to_paid_risk(value: PaidRisk) -> &'static str {
    match value {
        PaidRisk::PaidCapable => "paid_capable",
        PaidRisk::LocalOnly => "local_only",
        PaidRisk::CatalogOnly => "catalog_only",
        PaidRisk::NonInvocation => "non_invocation",
    }
}

pub fn parse_paid_risk(raw: &str) -> Result<PaidRisk> {
    match raw {
        "paid_capable" => Ok(PaidRisk::PaidCapable),
        "local_only" => Ok(PaidRisk::LocalOnly),
        "catalog_only" => Ok(PaidRisk::CatalogOnly),
        "non_invocation" => Ok(PaidRisk::NonInvocation),
        other => Err(DaemonError::Store(format!(
            "invalid paid_risk in model_invocations: {other}"
        ))),
    }
}

pub fn to_model_tier(value: ModelTier) -> &'static str {
    match value {
        ModelTier::Local => "local",
        ModelTier::Standard => "standard",
        ModelTier::Premium => "premium",
    }
}

pub fn parse_model_tier(raw: &str) -> Result<ModelTier> {
    match raw {
        "local" => Ok(ModelTier::Local),
        "standard" => Ok(ModelTier::Standard),
        "premium" => Ok(ModelTier::Premium),
        other => Err(DaemonError::Store(format!(
            "invalid model_tier in model_invocations: {other}"
        ))),
    }
}

pub fn to_confidence(value: ModelUsageConfidence) -> &'static str {
    match value {
        ModelUsageConfidence::Measured => "measured",
        ModelUsageConfidence::Estimated => "estimated",
        ModelUsageConfidence::Partial => "partial",
        ModelUsageConfidence::Stale => "stale",
        ModelUsageConfidence::Unavailable => "unavailable",
    }
}

pub fn parse_confidence(raw: &str) -> Result<ModelUsageConfidence> {
    match raw {
        "measured" => Ok(ModelUsageConfidence::Measured),
        "estimated" => Ok(ModelUsageConfidence::Estimated),
        "partial" => Ok(ModelUsageConfidence::Partial),
        "stale" => Ok(ModelUsageConfidence::Stale),
        "unavailable" => Ok(ModelUsageConfidence::Unavailable),
        other => Err(DaemonError::Store(format!(
            "invalid usage_confidence in model_invocations: {other}"
        ))),
    }
}

fn parse_admission_status(raw: &str) -> Result<AdmissionStatus> {
    match raw {
        "admitted" => Ok(AdmissionStatus::Admitted),
        "denied" => Ok(AdmissionStatus::Denied),
        "duplicate" => Ok(AdmissionStatus::Duplicate),
        other => Err(DaemonError::Store(format!(
            "invalid admission_status in model_invocations: {other}"
        ))),
    }
}

pub fn parse_admission_status_lossy(raw: &str) -> AdmissionStatus {
    parse_admission_status(raw).unwrap_or(AdmissionStatus::Unknown)
}

fn parse_invocation_status(raw: &str) -> Result<ModelInvocationStatus> {
    match raw {
        "running" => Ok(ModelInvocationStatus::Running),
        "cancellation_requested" => Ok(ModelInvocationStatus::CancellationRequested),
        "completed" => Ok(ModelInvocationStatus::Completed),
        "failed" => Ok(ModelInvocationStatus::Failed),
        "cancelled" => Ok(ModelInvocationStatus::Cancelled),
        "denied" => Ok(ModelInvocationStatus::Denied),
        other => Err(DaemonError::Store(format!(
            "invalid status in model_invocations: {other}"
        ))),
    }
}

pub fn parse_invocation_status_lossy(raw: &str) -> ModelInvocationStatus {
    parse_invocation_status(raw).unwrap_or(ModelInvocationStatus::Unknown)
}

pub fn parse_budget_scope_kind(raw: &str) -> Result<BudgetScopeKind> {
    match raw {
        "global" => Ok(BudgetScopeKind::Global),
        "provider" => Ok(BudgetScopeKind::Provider),
        "project" => Ok(BudgetScopeKind::Project),
        "session" => Ok(BudgetScopeKind::Session),
        "tree" => Ok(BudgetScopeKind::Tree),
        "workflow" => Ok(BudgetScopeKind::Workflow),
        "subsystem" => Ok(BudgetScopeKind::Subsystem),
        "retry" => Ok(BudgetScopeKind::Retry),
        "scheduled_job" => Ok(BudgetScopeKind::ScheduledJob),
        "issue_tracker" => Ok(BudgetScopeKind::IssueTracker),
        "recursive_graph" => Ok(BudgetScopeKind::RecursiveGraph),
        "operator" => Ok(BudgetScopeKind::Operator),
        other => Err(DaemonError::Store(format!(
            "invalid budget scope kind: {other}"
        ))),
    }
}

pub fn to_budget_scope_kind(value: BudgetScopeKind) -> &'static str {
    match value {
        BudgetScopeKind::Global => "global",
        BudgetScopeKind::Provider => "provider",
        BudgetScopeKind::Project => "project",
        BudgetScopeKind::Session => "session",
        BudgetScopeKind::Tree => "tree",
        BudgetScopeKind::Workflow => "workflow",
        BudgetScopeKind::Subsystem => "subsystem",
        BudgetScopeKind::Retry => "retry",
        BudgetScopeKind::ScheduledJob => "scheduled_job",
        BudgetScopeKind::IssueTracker => "issue_tracker",
        BudgetScopeKind::RecursiveGraph => "recursive_graph",
        BudgetScopeKind::Operator => "operator",
    }
}

pub fn parse_purpose(raw: &str) -> Result<ModelInvocationPurpose> {
    serde_json::from_value(serde_json::Value::String(raw.to_string()))
        .map_err(|e| DaemonError::Store(format!("invalid model invocation purpose in row: {e}")))
}
