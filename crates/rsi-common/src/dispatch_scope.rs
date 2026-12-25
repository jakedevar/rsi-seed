use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum DispatchScope {
    Project {},
    Restricted {
        initiative_ids: BTreeSet<Uuid>,
        issue_ids: BTreeSet<Uuid>,
    },
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchPreviewRequest {
    pub project_id: Option<Uuid>,
    pub proposed_scope: Option<DispatchScope>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DispatchScopeRead {
    pub project_id: Uuid,
    pub scope: DispatchScope,
}

#[derive(Debug, Serialize)]
pub struct DispatchPreview {
    pub project_id: Uuid,
    pub installation_id: Uuid,
    pub evaluated_at: chrono::DateTime<chrono::Utc>,
    pub scope: DispatchScope,
    pub proposed: bool,
    pub dispatch_ready_issues: bool,
    pub would_start: Vec<DispatchPreviewIssue>,
    pub held_in_scope: Vec<DispatchPreviewSkip>,
    pub excluded_by_scope: Vec<DispatchPreviewSkip>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub provider_pacing: Vec<DispatchProviderPacing>,
}

#[derive(Debug, Serialize)]
pub struct DispatchProviderPacing {
    pub provider: crate::types::SessionProvider,
    pub window_key: String,
    pub projected_exhaustion: chrono::DateTime<chrono::Utc>,
    pub resets_at: chrono::DateTime<chrono::Utc>,
    pub reason: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DispatchPreviewIssue {
    pub issue_id: Uuid,
    pub display_number: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_inheritance: Option<DispatchScopeInheritance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starter_reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DispatchScopeInheritance {
    pub ancestor_issue_id: Uuid,
    pub ancestor_statement: String,
    pub rolling_tip: String,
}

#[derive(Debug, Serialize)]
pub struct DispatchPreviewSkip {
    #[serde(flatten)]
    pub issue: DispatchPreviewIssue,
    pub code: String,
    pub reason: String,
    pub waits: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum DispatchScopeRequest {
    Get {
        project_id: Option<Uuid>,
    },
    Set {
        project_id: Option<Uuid>,
        initiative_ids: BTreeSet<Uuid>,
        issue_ids: BTreeSet<Uuid>,
        idempotency_key: String,
    },
    Clear {
        project_id: Option<Uuid>,
        idempotency_key: String,
    },
    Add {
        project_id: Option<Uuid>,
        issue_id: Uuid,
        idempotency_key: String,
    },
    Remove {
        project_id: Option<Uuid>,
        issue_id: Uuid,
        idempotency_key: String,
    },
    PlacementGet {
        project_id: Option<Uuid>,
    },
    PlacementSet {
        project_id: Option<Uuid>,
        peer_id: Uuid,
        enabled: bool,
        idempotency_key: String,
    },
    PlacementVeto {
        peer_id: Uuid,
        vetoed: bool,
        idempotency_key: String,
    },
    PlacementPeers {},
}

impl DispatchScopeRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        let key = match self {
            Self::Get { .. } | Self::PlacementGet { .. } | Self::PlacementPeers {} => return Ok(()),
            Self::Set {
                idempotency_key, ..
            }
            | Self::Clear {
                idempotency_key, ..
            }
            | Self::Add {
                idempotency_key, ..
            }
            | Self::Remove {
                idempotency_key, ..
            }
            | Self::PlacementSet {
                idempotency_key, ..
            }
            | Self::PlacementVeto {
                idempotency_key, ..
            } => idempotency_key,
        };
        if key.trim().is_empty() || key.len() > 128 {
            Err("dispatch_scope_invalid_request")
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_serializes_the_provider_window_pacing_reason() {
        let at = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let reset = at + chrono::TimeDelta::hours(2);
        let preview = DispatchPreview {
            project_id: Uuid::nil(),
            installation_id: Uuid::nil(),
            evaluated_at: at,
            scope: DispatchScope::Project {},
            proposed: false,
            dispatch_ready_issues: false,
            would_start: Vec::new(),
            held_in_scope: Vec::new(),
            excluded_by_scope: Vec::new(),
            provider_pacing: vec![DispatchProviderPacing {
                provider: crate::types::SessionProvider::Codex,
                window_key: "seven_day".into(),
                projected_exhaustion: at,
                resets_at: reset,
                reason: "Projected to exhaust before reset",
            }],
        };
        assert_eq!(
            serde_json::to_value(preview).unwrap()["provider_pacing"][0],
            serde_json::json!({
                "provider": "Codex",
                "window_key": "seven_day",
                "projected_exhaustion": at,
                "resets_at": reset,
                "reason": "Projected to exhaust before reset",
            })
        );
    }

    #[test]
    fn restricting_requires_both_sets_and_clearing_is_explicit() {
        for raw in [
            r#"{"action":"set","issue_ids":[],"idempotency_key":"a"}"#,
            r#"{"action":"clear","initiative_ids":[],"idempotency_key":"b"}"#,
            r#"{"action":"get","caller":"operator"}"#,
        ] {
            assert!(serde_json::from_str::<DispatchScopeRequest>(raw).is_err());
        }
        assert!(
            serde_json::from_str::<DispatchScope>(r#"{"mode":"project","issue_ids":[]}"#).is_err()
        );
    }
}
