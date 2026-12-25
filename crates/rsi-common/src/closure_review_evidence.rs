#![allow(clippy::missing_errors_doc)]

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt;
use uuid::Uuid;

use crate::event_provenance::canonical_uuid_serde;
use crate::types::{Sha256Digest, canonical_json_bounded, domain_separated_sha256};
use crate::verification_manifest::{VerificationManifest, parse_closure_v2_for_source};

pub const CLOSURE_REVIEW_ARTIFACT_SCHEMA_VERSION: u32 = 1;
pub const CLOSURE_MAX_TEXT_BYTES_V1: usize = 16 * 1024;
pub const CLOSURE_MAX_ARTIFACT_BYTES_V1: usize = 1024 * 1024;

macro_rules! validated_string {
    ($name:ident, $parser:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn parse(value: impl Into<String>) -> Result<Self, String> {
                let value = value.into();
                $parser(&value)?;
                Ok(Self(value))
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            #[must_use]
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl std::str::FromStr for $name {
            type Err = String;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::parse(value).map_err(serde::de::Error::custom)
            }
        }
    };
}

fn validate_git_sha(value: &str) -> Result<(), String> {
    if !matches!(value.len(), 40 | 64)
        || !value
            .as_bytes()
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    {
        return Err(
            "git SHA must contain exactly 40 or 64 lowercase hexadecimal characters".into(),
        );
    }
    Ok(())
}

fn validate_relative_evidence_path(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 1024
        || value.starts_with('/')
        || value
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
        || value.contains('\0')
        || value.contains('\\')
    {
        return Err("evidence path must be a canonical relative slash path".into());
    }
    Ok(())
}

validated_string!(ClosureGitShaV1, validate_git_sha);
validated_string!(ClosureEvidencePathV1, validate_relative_evidence_path);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosureReviewVerdictV1 {
    Accepted,
    ChangesRequired,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosureFindingSeverityV1 {
    Critical,
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosureFindingDispositionV1 {
    Unresolved,
    Resolved,
    Withdrawn,
    Duplicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosureAuditResultV1 {
    Pass,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureReviewerIdentityV1 {
    #[serde(with = "canonical_uuid_serde")]
    pub session_id: Uuid,
    #[serde(with = "canonical_uuid_serde")]
    pub model_invocation_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureReviewFindingV1 {
    pub id: String,
    pub severity: ClosureFindingSeverityV1,
    pub summary: String,
    pub disposition: ClosureFindingDispositionV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureScopePolicyAuditV1 {
    pub scope_result: ClosureAuditResultV1,
    pub policy_result: ClosureAuditResultV1,
    pub reviewed_scope: Vec<String>,
    pub review_policy_digest: Sha256Digest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureReviewArtifactV1 {
    pub schema_version: u32,
    pub reviewed_source_head: ClosureGitShaV1,
    pub reviewer: ClosureReviewerIdentityV1,
    pub verdict: ClosureReviewVerdictV1,
    pub findings: Vec<ClosureReviewFindingV1>,
    pub unresolved_finding_ids: Vec<String>,
    pub scope_policy_audit: ClosureScopePolicyAuditV1,
}

impl ClosureReviewArtifactV1 {
    pub fn validate(&self) -> Result<(), ClosureEvidenceValidationErrorV1> {
        if self.schema_version != CLOSURE_REVIEW_ARTIFACT_SCHEMA_VERSION {
            return Err(ClosureEvidenceValidationErrorV1::UnsupportedReviewSchema {
                found: self.schema_version,
            });
        }
        let mut ids = BTreeSet::new();
        let mut unresolved = BTreeSet::new();
        for finding in &self.findings {
            validate_finding_id(&finding.id)?;
            if !ids.insert(finding.id.clone()) {
                return Err(ClosureEvidenceValidationErrorV1::DuplicateFindingId {
                    id: finding.id.clone(),
                });
            }
            validate_bounded_text(
                "findings.summary",
                &finding.summary,
                CLOSURE_MAX_TEXT_BYTES_V1,
            )?;
            match finding.disposition {
                ClosureFindingDispositionV1::Unresolved => {
                    if finding.resolution.is_some() {
                        return Err(ClosureEvidenceValidationErrorV1::InvalidFindingResolution {
                            id: finding.id.clone(),
                        });
                    }
                    unresolved.insert(finding.id.clone());
                }
                _ => {
                    let Some(resolution) = finding.resolution.as_deref() else {
                        return Err(ClosureEvidenceValidationErrorV1::InvalidFindingResolution {
                            id: finding.id.clone(),
                        });
                    };
                    validate_bounded_text(
                        "findings.resolution",
                        resolution,
                        CLOSURE_MAX_TEXT_BYTES_V1,
                    )?;
                }
            }
        }
        let declared = self
            .unresolved_finding_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        if declared.len() != self.unresolved_finding_ids.len() || declared != unresolved {
            return Err(ClosureEvidenceValidationErrorV1::InconsistentUnresolvedFindingSet);
        }
        for scope in &self.scope_policy_audit.reviewed_scope {
            validate_bounded_text("scope_policy_audit.reviewed_scope", scope, 1024)?;
        }
        if self.verdict == ClosureReviewVerdictV1::Accepted {
            if self.scope_policy_audit.scope_result != ClosureAuditResultV1::Pass
                || self.scope_policy_audit.policy_result != ClosureAuditResultV1::Pass
            {
                return Err(ClosureEvidenceValidationErrorV1::AcceptedReviewAuditFailed);
            }
            if self.findings.iter().any(|finding| {
                finding.disposition == ClosureFindingDispositionV1::Unresolved
                    && matches!(
                        finding.severity,
                        ClosureFindingSeverityV1::Critical | ClosureFindingSeverityV1::High
                    )
            }) {
                return Err(ClosureEvidenceValidationErrorV1::AcceptedReviewHasBlockingFindings);
            }
        }
        Ok(())
    }

    pub fn canonical_finding_set_json(&self) -> Result<String, String> {
        let mut findings = self.findings.clone();
        findings.sort_by(|left, right| left.id.cmp(&right.id));
        let mut unresolved = self.unresolved_finding_ids.clone();
        unresolved.sort();
        canonical_json_bounded(&serde_json::json!({
            "findings": findings,
            "unresolved_finding_ids": unresolved,
        }))
    }

    pub fn finding_set_digest(&self) -> Result<String, String> {
        let json = self.canonical_finding_set_json()?;
        Ok(domain_separated_sha256(
            "closure-review-findings:v1",
            json.as_bytes(),
        ))
    }
}

pub fn parse_closure_review_artifact_v1(
    input: &str,
) -> Result<ClosureReviewArtifactV1, ClosureEvidenceValidationErrorV1> {
    if input.len() > CLOSURE_MAX_ARTIFACT_BYTES_V1 {
        return Err(ClosureEvidenceValidationErrorV1::ArtifactTooLarge);
    }
    let artifact: ClosureReviewArtifactV1 = strict_json_from_str(input)?;
    artifact.validate()?;
    Ok(artifact)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureEvidenceExpectationV1 {
    pub source_head: ClosureGitShaV1,
    #[serde(with = "canonical_uuid_serde")]
    pub reviewer_session_id: Uuid,
    #[serde(with = "canonical_uuid_serde")]
    pub model_invocation_id: Uuid,
    pub review_policy_digest: Sha256Digest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidatedClosureEvidenceBundleV1 {
    pub review: ClosureReviewArtifactV1,
    pub manifest: VerificationManifest,
    pub review_digest: String,
    pub finding_set_digest: String,
    pub manifest_digest: String,
}

pub fn validate_closure_evidence_bundle_v1(
    review_json: &str,
    manifest_markdown: &str,
    expected: &ClosureEvidenceExpectationV1,
) -> Result<ValidatedClosureEvidenceBundleV1, ClosureEvidenceValidationErrorV1> {
    let review = parse_closure_review_artifact_v1(review_json)?;
    if review.reviewed_source_head != expected.source_head {
        return Err(ClosureEvidenceValidationErrorV1::StaleReviewedSourceHead);
    }
    if review.reviewer.session_id != expected.reviewer_session_id
        || review.reviewer.model_invocation_id != expected.model_invocation_id
    {
        return Err(ClosureEvidenceValidationErrorV1::ReviewerCorrelationMismatch);
    }
    if review.scope_policy_audit.review_policy_digest != expected.review_policy_digest {
        return Err(ClosureEvidenceValidationErrorV1::ReviewPolicyDigestMismatch);
    }
    let manifest =
        parse_closure_v2_for_source(manifest_markdown, &expected.source_head).map_err(|error| {
            ClosureEvidenceValidationErrorV1::Manifest {
                message: format!("{error:?}"),
            }
        })?;
    let finding_set_digest = review.finding_set_digest().map_err(|message| {
        ClosureEvidenceValidationErrorV1::InvalidField {
            field: "findings".into(),
            message,
        }
    })?;
    Ok(ValidatedClosureEvidenceBundleV1 {
        review,
        manifest,
        review_digest: domain_separated_sha256(
            "closure-review-artifact:v1",
            review_json.as_bytes(),
        ),
        finding_set_digest,
        manifest_digest: domain_separated_sha256(
            "closure-verification-manifest:v2",
            manifest_markdown.as_bytes(),
        ),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ClosureEvidenceValidationErrorV1 {
    #[error("malformed strict JSON: {message}")]
    MalformedJson { message: String },
    #[error("duplicate JSON key `{key}`")]
    DuplicateJsonKey { key: String },
    #[error("unsupported review schema {found}")]
    UnsupportedReviewSchema { found: u32 },
    #[error("artifact exceeds the Closure evidence size bound")]
    ArtifactTooLarge,
    #[error("invalid field `{field}`: {message}")]
    InvalidField { field: String, message: String },
    #[error("duplicate review finding id `{id}`")]
    DuplicateFindingId { id: String },
    #[error("finding `{id}` has an invalid resolution/disposition combination")]
    InvalidFindingResolution { id: String },
    #[error("unresolved finding ids do not exactly match unresolved findings")]
    InconsistentUnresolvedFindingSet,
    #[error("accepted review has a failed scope or policy audit")]
    AcceptedReviewAuditFailed,
    #[error("accepted review has unresolved critical/high findings")]
    AcceptedReviewHasBlockingFindings,
    #[error("reviewed source head does not equal the sealed source head")]
    StaleReviewedSourceHead,
    #[error("reviewer session/model invocation correlation mismatch")]
    ReviewerCorrelationMismatch,
    #[error("review policy digest mismatch")]
    ReviewPolicyDigestMismatch,
    #[error("Closure manifest validation failed: {message}")]
    Manifest { message: String },
}

fn strict_json_from_str<T>(input: &str) -> Result<T, ClosureEvidenceValidationErrorV1>
where
    T: serde::de::DeserializeOwned,
{
    let mut deserializer = serde_json::Deserializer::from_str(input);
    let value = NoDuplicateValueSeed
        .deserialize(&mut deserializer)
        .map_err(map_json_error)?;
    deserializer.end().map_err(map_json_error)?;
    serde_json::from_value(value).map_err(map_json_error)
}

fn map_json_error(error: serde_json::Error) -> ClosureEvidenceValidationErrorV1 {
    let message = error.to_string();
    if let Some(key) = message
        .strip_prefix("duplicate JSON key `")
        .and_then(|tail| tail.split_once('`').map(|(key, _)| key.to_string()))
    {
        ClosureEvidenceValidationErrorV1::DuplicateJsonKey { key }
    } else {
        ClosureEvidenceValidationErrorV1::MalformedJson { message }
    }
}

struct NoDuplicateValueSeed;

impl<'de> DeserializeSeed<'de> for NoDuplicateValueSeed {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(NoDuplicateValueVisitor)
    }
}

struct NoDuplicateValueVisitor;

impl<'de> Visitor<'de> for NoDuplicateValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite JSON number"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Value::String(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(Value::String(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        NoDuplicateValueSeed.deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element_seed(NoDuplicateValueSeed)? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut values = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if values.contains_key(&key) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate JSON key `{key}`"
                )));
            }
            let value = map.next_value_seed(NoDuplicateValueSeed)?;
            values.insert(key, value);
        }
        Ok(Value::Object(values))
    }
}

fn validate_bounded_text(
    field: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), ClosureEvidenceValidationErrorV1> {
    if value.trim().is_empty() || value.len() > max_bytes || value.contains('\0') {
        return Err(ClosureEvidenceValidationErrorV1::InvalidField {
            field: field.into(),
            message: format!("must contain 1..={max_bytes} bytes without NUL"),
        });
    }
    Ok(())
}

fn validate_finding_id(value: &str) -> Result<(), ClosureEvidenceValidationErrorV1> {
    let valid = !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_uppercase()
        && value.bytes().all(|byte| {
            byte.is_ascii_uppercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        });
    if valid {
        Ok(())
    } else {
        Err(ClosureEvidenceValidationErrorV1::InvalidField {
            field: "findings.id".into(),
            message: "must match ^[A-Z][A-Z0-9._-]{0,63}$".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(character: char) -> ClosureGitShaV1 {
        ClosureGitShaV1::parse(character.to_string().repeat(40)).expect("test sha")
    }

    fn digest(character: char) -> Sha256Digest {
        Sha256Digest::parse(format!("sha256:{}", character.to_string().repeat(64)))
            .expect("test digest")
    }

    #[test]
    fn git_shas_are_canonical() {
        assert!(ClosureGitShaV1::parse("A".repeat(40)).is_err());
        assert!(ClosureGitShaV1::parse("a".repeat(39)).is_err());
    }

    #[test]
    fn reviewer_ids_require_canonical_uuid_text() {
        let uuid = Uuid::new_v4();
        let canonical = uuid.to_string();
        let reviewer = ClosureReviewerIdentityV1 {
            session_id: uuid,
            model_invocation_id: Uuid::new_v4(),
        };
        let mut wire = serde_json::to_value(reviewer).unwrap();
        wire["session_id"] = serde_json::Value::String(canonical.to_uppercase());
        assert!(
            serde_json::from_value::<ClosureReviewerIdentityV1>(wire).is_err(),
            "plain session/invocation UUID fields share the canonical boundary"
        );
    }

    #[test]
    fn review_artifact_enforces_unresolved_set_and_policy() {
        let artifact = ClosureReviewArtifactV1 {
            schema_version: 1,
            reviewed_source_head: sha('a'),
            reviewer: ClosureReviewerIdentityV1 {
                session_id: Uuid::new_v4(),
                model_invocation_id: Uuid::new_v4(),
            },
            verdict: ClosureReviewVerdictV1::Accepted,
            findings: vec![ClosureReviewFindingV1 {
                id: "F-001".into(),
                severity: ClosureFindingSeverityV1::High,
                summary: "unresolved issue".into(),
                disposition: ClosureFindingDispositionV1::Unresolved,
                resolution: None,
            }],
            unresolved_finding_ids: vec!["F-001".into()],
            scope_policy_audit: ClosureScopePolicyAuditV1 {
                scope_result: ClosureAuditResultV1::Pass,
                policy_result: ClosureAuditResultV1::Pass,
                reviewed_scope: vec!["crates/rsi-common".into()],
                review_policy_digest: digest('a'),
            },
        };
        assert_eq!(
            artifact.validate(),
            Err(ClosureEvidenceValidationErrorV1::AcceptedReviewHasBlockingFindings)
        );
    }

    #[test]
    fn closure_review_rejects_unknown_schema_and_stale_reviewed_sha() {
        let reviewer_session_id = Uuid::new_v4();
        let model_invocation_id = Uuid::new_v4();
        let review_policy_digest = digest('c');
        let artifact = ClosureReviewArtifactV1 {
            schema_version: CLOSURE_REVIEW_ARTIFACT_SCHEMA_VERSION,
            reviewed_source_head: sha('a'),
            reviewer: ClosureReviewerIdentityV1 {
                session_id: reviewer_session_id,
                model_invocation_id,
            },
            verdict: ClosureReviewVerdictV1::Accepted,
            findings: Vec::new(),
            unresolved_finding_ids: Vec::new(),
            scope_policy_audit: ClosureScopePolicyAuditV1 {
                scope_result: ClosureAuditResultV1::Pass,
                policy_result: ClosureAuditResultV1::Pass,
                reviewed_scope: vec!["K1".into()],
                review_policy_digest: review_policy_digest.clone(),
            },
        };
        let review_json = serde_json::to_string(&artifact).expect("review JSON");
        let unknown = review_json.replacen("\"schema_version\":1", "\"schema_version\":99", 1);
        assert_eq!(
            parse_closure_review_artifact_v1(&unknown),
            Err(ClosureEvidenceValidationErrorV1::UnsupportedReviewSchema { found: 99 })
        );

        let manifest = format!(
            "---\nschema_version: 2\nsource_head: {}\nticket: K1\nplan_doc: thoughts/shared/plans/closure.md\ngenerated: 2026-08-14T12:00:00Z\nphases_sealed: [1]\nstatus: verified\n---\n\n# Verification Manifest - K1\n\n## Phase 1 - Closure\n\n### Automated\n- [PASS] exact source\n  satisfies: F-003\n\n### Daemon-level\n- (none)\n\n### TUI manual\n- (none)\n",
            sha('a')
        );
        let expectation = ClosureEvidenceExpectationV1 {
            source_head: sha('b'),
            reviewer_session_id,
            model_invocation_id,
            review_policy_digest,
        };
        assert_eq!(
            validate_closure_evidence_bundle_v1(&review_json, &manifest, &expectation),
            Err(ClosureEvidenceValidationErrorV1::StaleReviewedSourceHead)
        );
    }
}
