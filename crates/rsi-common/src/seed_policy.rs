//! #9603: Narrow constrained turn-policy wire contract (`P4` / `D3c`):
//! immutable, credential-free [`SeedPolicySnapshotV1`] -> narrow proposed
//! [`SeedPolicyPlanV1`] -> protected [`ValidatedSeedPolicyPlan`].

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::types::SessionProvider;

/// #9603: Current wire schema version for [`SeedPolicySnapshotV1`] and [`SeedPolicyPlanV1`].
pub const SEED_POLICY_SCHEMA_VERSION: u32 = 1;

/// #9603: Maximum UTF-8 byte length of [`SeedPolicySnapshotV1::query_preview`].
pub const SEED_POLICY_QUERY_PREVIEW_MAX_BYTES: usize = 4096;

/// #9603: Maximum UTF-8 byte length of [`SeedPolicyPlanV1::tail_guidance`].
pub const SEED_POLICY_TAIL_GUIDANCE_MAX_BYTES: usize = 2048;

/// #9603: Maximum UTF-8 byte length of [`SeedPolicyPlanV1::recall_query`].
pub const SEED_POLICY_RECALL_QUERY_MAX_BYTES: usize = 512;

/// #9603: Maximum number of `D2` memory items a policy plan may request.
pub const SEED_POLICY_RECALL_MAX_LIMIT: usize = 8;

/// #9603: Maximum UTF-8 byte length of [`SeedPolicyPlanV1::recommended_model`].
pub const SEED_POLICY_MODEL_MAX_BYTES: usize = 256;

/// #9603: Maximum UTF-8 byte length of [`SeedPolicyPlanV1::recommended_effort`].
pub const SEED_POLICY_EFFORT_MAX_BYTES: usize = 64;

/// #9603: Maximum UTF-8 byte length of [`SeedPolicyPlanV1::reason`].
pub const SEED_POLICY_REASON_MAX_BYTES: usize = 1024;

/// #9603: Opening delimiter of the policy tail block appended strictly after user turn text.
pub const SEED_POLICY_TAIL_START: &str = "[seed-policy-tail]";

/// #9603: Closing delimiter of the policy tail block appended strictly after user turn text.
pub const SEED_POLICY_TAIL_END: &str = "[/seed-policy-tail]";

/// #9603: Stable refusal code when `<seed_home>/grown/policy` integrity checks fail closed.
/// #9679: the only policy code that refuses a turn. The codes below name the
/// cause in a [`SEED_POLICY_FAILURE_METADATA_KEY`] event and the turn runs
/// without the policy.
pub const ERR_POLICY_INTEGRITY_REFUSED: &str = "policy_integrity_refused";

/// #9679: metadata key of the `System` event that records a dropped policy, as
/// `{"code": ..., "detail": ...}`.
pub const SEED_POLICY_FAILURE_METADATA_KEY: &str = "policy_failure";

/// #9679: byte bound of that event's single-line `detail`.
pub const SEED_POLICY_FAILURE_DETAIL_MAX_BYTES: usize = 256;

/// #9603: Stable code when a policy plan fails validation or asks for what it may not have.
pub const ERR_POLICY_PLAN_INVALID: &str = "policy_plan_invalid";

/// #9603: Stable code when a policy plan tries to override an operator-pinned model or effort.
pub const ERR_POLICY_PINNED_OVERRIDE_REFUSED: &str = "policy_pinned_override_refused";

/// #9603: Stable code when the policy cannot be staged or spawned, or exits unsuccessfully.
pub const ERR_POLICY_EXECUTION_FAILED: &str = "policy_execution_failed";

/// #9603: Stable code when the policy subprocess exceeds its timeout.
pub const ERR_POLICY_TIMEOUT: &str = "policy_timeout";

/// #9603: Stable code when the policy subprocess exceeds the 64 KiB stdio cap.
pub const ERR_POLICY_OUTPUT_TOO_LARGE: &str = "policy_output_too_large";

/// #9603: Immutable, credential-free turn snapshot passed on stdin to the constrained
/// local policy subprocess. Carries zero credentials, OAuth tokens, environment secrets,
/// or filesystem paths outside abstract IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedPolicySnapshotV1 {
    pub schema_version: u32,
    pub session_id: Uuid,
    pub launch_project_id: Option<Uuid>,
    pub turn_number: u32,
    pub is_resume: bool,
    pub provider: SessionProvider,
    pub requested_model: Option<String>,
    pub requested_effort: Option<String>,
    pub model_pinned_by_operator: bool,
    pub effort_pinned_by_operator: bool,
    pub grown_instructions_digest: Option<String>,
    pub query_byte_len: usize,
    pub query_preview: String,
}

impl SeedPolicySnapshotV1 {
    /// #9603: Construct a schema-v1 turn snapshot with UTF-8-safe bounded `query_preview`.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: Uuid,
        launch_project_id: Option<Uuid>,
        turn_number: u32,
        is_resume: bool,
        provider: SessionProvider,
        requested_model: Option<String>,
        requested_effort: Option<String>,
        model_pinned_by_operator: bool,
        effort_pinned_by_operator: bool,
        grown_instructions_digest: Option<String>,
        query: &str,
    ) -> Self {
        Self {
            schema_version: SEED_POLICY_SCHEMA_VERSION,
            session_id,
            launch_project_id,
            turn_number,
            is_resume,
            provider,
            requested_model,
            requested_effort,
            model_pinned_by_operator,
            effort_pinned_by_operator,
            grown_instructions_digest,
            query_byte_len: query.len(),
            query_preview: truncate_query_preview(query),
        }
    }
}

/// #9603: Truncate `query` to at most [`SEED_POLICY_QUERY_PREVIEW_MAX_BYTES`] UTF-8 bytes
/// without splitting a multi-byte scalar value.
#[must_use]
pub fn truncate_query_preview(query: &str) -> String {
    let mut end = query.len().min(SEED_POLICY_QUERY_PREVIEW_MAX_BYTES);
    while end > 0 && !query.is_char_boundary(end) {
        end -= 1;
    }
    query[..end].to_string()
}

/// #9603: Narrow untrusted turn-policy proposal returned on stdout by the constrained
/// policy subprocess. Carries zero authority over sandbox roots, filesystem permissions,
/// operator keys, process custody, or memory mutation/deletion.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedPolicyPlanV1 {
    pub schema_version: u32,
    #[serde(default)]
    pub recommended_model: Option<String>,
    #[serde(default)]
    pub recommended_effort: Option<String>,
    #[serde(default)]
    pub recall_query: Option<String>,
    #[serde(default)]
    pub recall_limit: Option<usize>,
    #[serde(default)]
    pub include_personal_recall: Option<bool>,
    #[serde(default)]
    pub tail_guidance: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// #9603: Fail-closed validation errors produced by [`validate_policy_plan`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SeedPolicyError {
    #[error(
        "unsupported policy snapshot schema_version {0}; expected {SEED_POLICY_SCHEMA_VERSION}"
    )]
    UnsupportedSnapshotSchemaVersion(u32),
    #[error("policy snapshot query_preview ({actual_bytes} bytes) exceeds {max_bytes}-byte limit")]
    SnapshotPreviewTooLarge {
        max_bytes: usize,
        actual_bytes: usize,
    },
    #[error("unsupported policy plan schema_version {0}; expected {SEED_POLICY_SCHEMA_VERSION}")]
    UnsupportedSchemaVersion(u32),
    #[error("policy plan field `{field}` must not contain NUL bytes")]
    NulByte { field: &'static str },
    #[error("policy plan field `{field}` must not be blank")]
    BlankField { field: &'static str },
    #[error("policy plan field `{field}` must not contain control characters")]
    ControlCharacters { field: &'static str },
    #[error("policy plan field `{field}` ({actual_bytes} bytes) exceeds {max_bytes}-byte limit")]
    FieldTooLarge {
        field: &'static str,
        max_bytes: usize,
        actual_bytes: usize,
    },
    #[error("policy plan `recall_limit` ({0}) must be in 1..={SEED_POLICY_RECALL_MAX_LIMIT}")]
    InvalidRecallLimit(usize),
    #[error("policy plan cannot override operator-pinned `recommended_model`")]
    ModelPinnedByOperator,
    #[error("policy plan cannot override operator-pinned `recommended_effort`")]
    EffortPinnedByOperator,
}

impl SeedPolicyError {
    /// #9603: Stable refusal code for structured daemon RPC errors.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ModelPinnedByOperator | Self::EffortPinnedByOperator => {
                ERR_POLICY_PINNED_OVERRIDE_REFUSED
            }
            Self::UnsupportedSnapshotSchemaVersion(_)
            | Self::SnapshotPreviewTooLarge { .. }
            | Self::UnsupportedSchemaVersion(_)
            | Self::NulByte { .. }
            | Self::BlankField { .. }
            | Self::ControlCharacters { .. }
            | Self::FieldTooLarge { .. }
            | Self::InvalidRecallLimit(_) => ERR_POLICY_PLAN_INVALID,
        }
    }
}

/// #9603: Validated turn-policy plan accepted by the protected daemon.
/// Constructible only via [`validate_policy_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSeedPolicyPlan {
    recommended_model: Option<String>,
    recommended_effort: Option<String>,
    recall_query: Option<String>,
    recall_limit: Option<usize>,
    include_personal_recall: Option<bool>,
    tail_guidance: Option<String>,
    reason: Option<String>,
}

impl ValidatedSeedPolicyPlan {
    #[must_use]
    pub fn recommended_model(&self) -> Option<&str> {
        self.recommended_model.as_deref()
    }

    #[must_use]
    pub fn recommended_effort(&self) -> Option<&str> {
        self.recommended_effort.as_deref()
    }

    #[must_use]
    pub fn recall_query(&self) -> Option<&str> {
        self.recall_query.as_deref()
    }

    #[must_use]
    pub const fn recall_limit(&self) -> Option<usize> {
        self.recall_limit
    }

    #[must_use]
    pub const fn include_personal_recall(&self) -> Option<bool> {
        self.include_personal_recall
    }

    /// #9603: True when the plan asks `seedd` to execute bounded on-demand `D2` recall.
    #[must_use]
    pub const fn requests_recall(&self) -> bool {
        self.recall_query.is_some()
            || self.recall_limit.is_some()
            || self.include_personal_recall.is_some()
    }

    #[must_use]
    pub fn tail_guidance(&self) -> Option<&str> {
        self.tail_guidance.as_deref()
    }

    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
}

#[derive(Clone, Copy)]
enum ControlCharPolicy {
    RejectAll,
    AllowNewlineAndTabOnly,
}

fn has_forbidden_control_char(value: &str, policy: ControlCharPolicy) -> bool {
    match policy {
        ControlCharPolicy::RejectAll => value.chars().any(char::is_control),
        ControlCharPolicy::AllowNewlineAndTabOnly => value
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\t'),
    }
}

fn validate_optional_text(
    field: &'static str,
    raw: Option<String>,
    max_bytes: usize,
    control_policy: ControlCharPolicy,
) -> Result<Option<String>, SeedPolicyError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    if value.contains('\0') {
        return Err(SeedPolicyError::NulByte { field });
    }
    if value.len() > max_bytes {
        return Err(SeedPolicyError::FieldTooLarge {
            field,
            max_bytes,
            actual_bytes: value.len(),
        });
    }
    if has_forbidden_control_char(&value, control_policy) {
        return Err(SeedPolicyError::ControlCharacters { field });
    }
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(SeedPolicyError::BlankField { field });
    }
    Ok(Some(trimmed.to_string()))
}

/// #9603: Strictly validate an untrusted [`SeedPolicyPlanV1`] against its immutable
/// [`SeedPolicySnapshotV1`], failing closed on unknown schema versions, NUL bytes,
/// control characters, blank-only strings, oversized fields, invalid `recall_limit`,
/// or any attempt to override operator-pinned `recommended_model` / `recommended_effort`.
pub fn validate_policy_plan(
    snapshot: &SeedPolicySnapshotV1,
    plan: SeedPolicyPlanV1,
) -> Result<ValidatedSeedPolicyPlan, SeedPolicyError> {
    if snapshot.schema_version != SEED_POLICY_SCHEMA_VERSION {
        return Err(SeedPolicyError::UnsupportedSnapshotSchemaVersion(
            snapshot.schema_version,
        ));
    }
    if snapshot.query_preview.len() > SEED_POLICY_QUERY_PREVIEW_MAX_BYTES {
        return Err(SeedPolicyError::SnapshotPreviewTooLarge {
            max_bytes: SEED_POLICY_QUERY_PREVIEW_MAX_BYTES,
            actual_bytes: snapshot.query_preview.len(),
        });
    }
    if plan.schema_version != SEED_POLICY_SCHEMA_VERSION {
        return Err(SeedPolicyError::UnsupportedSchemaVersion(
            plan.schema_version,
        ));
    }

    let recommended_model = validate_optional_text(
        "recommended_model",
        plan.recommended_model,
        SEED_POLICY_MODEL_MAX_BYTES,
        ControlCharPolicy::RejectAll,
    )?;
    let recommended_effort = validate_optional_text(
        "recommended_effort",
        plan.recommended_effort,
        SEED_POLICY_EFFORT_MAX_BYTES,
        ControlCharPolicy::RejectAll,
    )?;
    let recall_query = validate_optional_text(
        "recall_query",
        plan.recall_query,
        SEED_POLICY_RECALL_QUERY_MAX_BYTES,
        ControlCharPolicy::RejectAll,
    )?;
    let tail_guidance = validate_optional_text(
        "tail_guidance",
        plan.tail_guidance,
        SEED_POLICY_TAIL_GUIDANCE_MAX_BYTES,
        ControlCharPolicy::AllowNewlineAndTabOnly,
    )?;
    let reason = validate_optional_text(
        "reason",
        plan.reason,
        SEED_POLICY_REASON_MAX_BYTES,
        ControlCharPolicy::RejectAll,
    )?;

    if let Some(limit) = plan.recall_limit
        && (limit == 0 || limit > SEED_POLICY_RECALL_MAX_LIMIT)
    {
        return Err(SeedPolicyError::InvalidRecallLimit(limit));
    }

    if snapshot.model_pinned_by_operator && recommended_model.is_some() {
        return Err(SeedPolicyError::ModelPinnedByOperator);
    }
    if snapshot.effort_pinned_by_operator && recommended_effort.is_some() {
        return Err(SeedPolicyError::EffortPinnedByOperator);
    }

    Ok(ValidatedSeedPolicyPlan {
        recommended_model,
        recommended_effort,
        recall_query,
        recall_limit: plan.recall_limit,
        include_personal_recall: plan.include_personal_recall,
        tail_guidance,
        reason,
    })
}

/// #9603: Append bounded `D2` recall and optional `tail_guidance` strictly as a clearly
/// delimited tail block after `original_query`, leaving the static system prompt and grown
/// instruction slots (`P6` prefix) untouched. Returns `original_query` byte-identical when
/// both recall and guidance are absent.
#[must_use]
pub fn compose_policy_tail_prompt(
    original_query: &str,
    recall_rendered: Option<&str>,
    tail_guidance: Option<&str>,
) -> String {
    let recall = recall_rendered.map(str::trim).filter(|s| !s.is_empty());
    let guidance = tail_guidance.map(str::trim).filter(|s| !s.is_empty());
    if recall.is_none() && guidance.is_none() {
        return original_query.to_string();
    }

    let mut out = String::with_capacity(
        original_query.len() + recall.map_or(0, str::len) + guidance.map_or(0, str::len) + 96,
    );
    out.push_str(original_query);
    out.push_str("\n\n");
    out.push_str(SEED_POLICY_TAIL_START);
    if let Some(recalled) = recall {
        out.push_str("\n### Recalled Memory\n");
        out.push_str(recalled);
    }
    if let Some(guidance) = guidance {
        if recall.is_some() {
            out.push('\n');
        }
        out.push_str("\n### Policy Guidance\n");
        out.push_str(guidance);
    }
    out.push('\n');
    out.push_str(SEED_POLICY_TAIL_END);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(
        model_pinned: bool,
        effort_pinned: bool,
        query: &str,
    ) -> SeedPolicySnapshotV1 {
        SeedPolicySnapshotV1::new(
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
            1,
            false,
            SessionProvider::Claude,
            model_pinned.then(|| "claude-opus-5-5".to_string()),
            effort_pinned.then(|| "high".to_string()),
            model_pinned,
            effort_pinned,
            Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into()),
            query,
        )
    }

    fn base_plan() -> SeedPolicyPlanV1 {
        SeedPolicyPlanV1 {
            schema_version: SEED_POLICY_SCHEMA_VERSION,
            ..SeedPolicyPlanV1::default()
        }
    }

    #[test]
    fn snapshot_preview_truncates_utf8_safely_at_4096_bytes() {
        // #9603: 4-byte emoji placed directly across the 4096-byte boundary must never panic.
        let mut query = "a".repeat(4094);
        query.push('🦀');
        query.push_str("tail");
        assert_eq!(query.len(), 4102);

        let snap = sample_snapshot(false, false, &query);
        assert_eq!(snap.schema_version, 1);
        assert_eq!(snap.query_byte_len, 4102);
        assert_eq!(snap.query_preview.len(), 4094);
        assert!(snap.query_preview.len() <= SEED_POLICY_QUERY_PREVIEW_MAX_BYTES);
        assert!(snap.query_preview.is_ascii());
    }

    #[test]
    fn snapshot_and_plan_deny_unknown_fields() {
        let bad_snap = serde_json::json!({
            "schema_version": 1,
            "session_id": Uuid::new_v4(),
            "launch_project_id": null,
            "turn_number": 1,
            "is_resume": false,
            "provider": "claude",
            "requested_model": null,
            "requested_effort": null,
            "model_pinned_by_operator": false,
            "effort_pinned_by_operator": false,
            "grown_instructions_digest": null,
            "query_byte_len": 2,
            "query_preview": "hi",
            "operator_key": "forbidden"
        });
        assert!(serde_json::from_value::<SeedPolicySnapshotV1>(bad_snap).is_err());

        let bad_plan = serde_json::json!({
            "schema_version": 1,
            "sandbox_root": "/tmp/escape"
        });
        assert!(serde_json::from_value::<SeedPolicyPlanV1>(bad_plan).is_err());
    }

    #[test]
    fn validate_policy_plan_accepts_valid_unpinned_plan_and_tail_guidance_newlines() {
        let snap = sample_snapshot(false, false, "Fix migration ordering");
        let plan = SeedPolicyPlanV1 {
            schema_version: 1,
            recommended_model: Some(" claude-sonnet-5 ".into()),
            recommended_effort: Some(" high ".into()),
            recall_query: Some(" sqlite migration ".into()),
            recall_limit: Some(4),
            include_personal_recall: Some(false),
            tail_guidance: Some(" Keep schema changes additive.\n\tCheck rollback safety. ".into()),
            reason: Some(" matched schema keywords ".into()),
        };

        let valid = validate_policy_plan(&snap, plan).expect("valid plan");
        assert_eq!(valid.recommended_model(), Some("claude-sonnet-5"));
        assert_eq!(valid.recommended_effort(), Some("high"));
        assert_eq!(valid.recall_query(), Some("sqlite migration"));
        assert_eq!(valid.recall_limit(), Some(4));
        assert_eq!(valid.include_personal_recall(), Some(false));
        assert!(valid.requests_recall());
        assert_eq!(
            valid.tail_guidance(),
            Some("Keep schema changes additive.\n\tCheck rollback safety.")
        );
        assert_eq!(valid.reason(), Some("matched schema keywords"));
    }

    #[test]
    fn validate_policy_plan_rejects_bad_version_nul_blank_bounds_and_pinned_overrides() {
        let unpinned = sample_snapshot(false, false, "hello");

        // #9603: Unknown schema_version must fail closed.
        let mut p = base_plan();
        p.schema_version = 2;
        assert_eq!(
            validate_policy_plan(&unpinned, p).unwrap_err(),
            SeedPolicyError::UnsupportedSchemaVersion(2)
        );

        // #9603: NUL byte in any string field must fail closed.
        let mut p = base_plan();
        p.tail_guidance = Some("bad\0guidance".into());
        assert_eq!(
            validate_policy_plan(&unpinned, p).unwrap_err(),
            SeedPolicyError::NulByte {
                field: "tail_guidance"
            }
        );

        // #9603: Blank-only strings must fail closed.
        let mut p = base_plan();
        p.recall_query = Some("    ".into());
        assert_eq!(
            validate_policy_plan(&unpinned, p).unwrap_err(),
            SeedPolicyError::BlankField {
                field: "recall_query"
            }
        );
        let mut p = base_plan();
        p.tail_guidance = Some("  \n\t  ".into());
        assert_eq!(
            validate_policy_plan(&unpinned, p).unwrap_err(),
            SeedPolicyError::BlankField {
                field: "tail_guidance"
            }
        );

        // #9603: tail_guidance > 2048 bytes must fail closed.
        let mut p = base_plan();
        p.tail_guidance = Some("x".repeat(SEED_POLICY_TAIL_GUIDANCE_MAX_BYTES + 1));
        assert_eq!(
            validate_policy_plan(&unpinned, p).unwrap_err(),
            SeedPolicyError::FieldTooLarge {
                field: "tail_guidance",
                max_bytes: SEED_POLICY_TAIL_GUIDANCE_MAX_BYTES,
                actual_bytes: SEED_POLICY_TAIL_GUIDANCE_MAX_BYTES + 1,
            }
        );

        // #9603: recall_query > 512 bytes must fail closed.
        let mut p = base_plan();
        p.recall_query = Some("q".repeat(SEED_POLICY_RECALL_QUERY_MAX_BYTES + 1));
        assert_eq!(
            validate_policy_plan(&unpinned, p).unwrap_err(),
            SeedPolicyError::FieldTooLarge {
                field: "recall_query",
                max_bytes: SEED_POLICY_RECALL_QUERY_MAX_BYTES,
                actual_bytes: SEED_POLICY_RECALL_QUERY_MAX_BYTES + 1,
            }
        );

        // #9603: recall_limit == 0 and > 8 must fail closed.
        let mut p = base_plan();
        p.recall_limit = Some(0);
        assert_eq!(
            validate_policy_plan(&unpinned, p).unwrap_err(),
            SeedPolicyError::InvalidRecallLimit(0)
        );
        let mut p = base_plan();
        p.recall_limit = Some(SEED_POLICY_RECALL_MAX_LIMIT + 1);
        assert_eq!(
            validate_policy_plan(&unpinned, p).unwrap_err(),
            SeedPolicyError::InvalidRecallLimit(SEED_POLICY_RECALL_MAX_LIMIT + 1)
        );

        // #9603: Operator-pinned model override must fail closed.
        let model_pinned = sample_snapshot(true, false, "hello");
        let mut p = base_plan();
        p.recommended_model = Some("claude-sonnet-5".into());
        let err = validate_policy_plan(&model_pinned, p).unwrap_err();
        assert_eq!(err, SeedPolicyError::ModelPinnedByOperator);
        assert_eq!(err.code(), ERR_POLICY_PINNED_OVERRIDE_REFUSED);

        // #9603: Operator-pinned effort override must fail closed.
        let effort_pinned = sample_snapshot(false, true, "hello");
        let mut p = base_plan();
        p.recommended_effort = Some("low".into());
        let err = validate_policy_plan(&effort_pinned, p).unwrap_err();
        assert_eq!(err, SeedPolicyError::EffortPinnedByOperator);
        assert_eq!(err.code(), ERR_POLICY_PINNED_OVERRIDE_REFUSED);
    }

    #[test]
    fn validate_policy_plan_enforces_consistent_control_character_rejection() {
        let unpinned = sample_snapshot(false, false, "hello");

        // #9603: recommended_model, recommended_effort, recall_query, and reason reject ALL controls.
        for bad in ["a\nb", "a\rb", "a\tb", "a\x1bb", "a\x7fb", "a\u{0085}b"] {
            let mut p = base_plan();
            p.recommended_model = Some(bad.into());
            assert_eq!(
                validate_policy_plan(&unpinned, p).unwrap_err(),
                SeedPolicyError::ControlCharacters {
                    field: "recommended_model"
                }
            );
            let mut p = base_plan();
            p.recommended_effort = Some(bad.into());
            assert_eq!(
                validate_policy_plan(&unpinned, p).unwrap_err(),
                SeedPolicyError::ControlCharacters {
                    field: "recommended_effort"
                }
            );
            let mut p = base_plan();
            p.recall_query = Some(bad.into());
            assert_eq!(
                validate_policy_plan(&unpinned, p).unwrap_err(),
                SeedPolicyError::ControlCharacters {
                    field: "recall_query"
                }
            );
            let mut p = base_plan();
            p.reason = Some(bad.into());
            assert_eq!(
                validate_policy_plan(&unpinned, p).unwrap_err(),
                SeedPolicyError::ControlCharacters { field: "reason" }
            );
        }

        // #9603: tail_guidance allows \n and \t but rejects \r, C0, DEL (0x7f), and C1 controls.
        for bad in [
            "line1\r\nline2",
            "esc\x1b[31m",
            "del\x7fchar",
            "c1\u{0085}ctrl",
        ] {
            let mut p = base_plan();
            p.tail_guidance = Some(bad.into());
            assert_eq!(
                validate_policy_plan(&unpinned, p).unwrap_err(),
                SeedPolicyError::ControlCharacters {
                    field: "tail_guidance"
                }
            );
        }
    }

    #[test]
    fn compose_policy_tail_prompt_preserves_original_when_empty_and_delimits_tail() {
        assert_eq!(
            compose_policy_tail_prompt("exact query", None, None),
            "exact query"
        );
        assert_eq!(
            compose_policy_tail_prompt("exact query", Some("   "), Some("")),
            "exact query"
        );

        let composed = compose_policy_tail_prompt(
            "Check SQLite version",
            Some("The current conversation overrides anything below.\n- [id=1] SQLite 3.45"),
            Some("Verify migrations are additive."),
        );
        assert!(composed.starts_with("Check SQLite version\n\n[seed-policy-tail]\n"));
        assert!(
            composed.contains(
                "### Recalled Memory\nThe current conversation overrides anything below."
            )
        );
        assert!(composed.contains("### Policy Guidance\nVerify migrations are additive."));
        assert!(composed.ends_with("\n[/seed-policy-tail]"));
    }
}
