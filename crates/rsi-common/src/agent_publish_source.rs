//! `AgentPublishSource` (hub #6637, slice S4 of #6635): a worker asks the
//! daemon to publish its own sandbox branch to `origin`, so a fenced worker
//! needs no push credential.
//!
//! The only target is the caller's own allocation: the request may repeat the
//! caller's own session id (`source_session_id`) but cannot name another
//! sandbox, a ref or a remote. The result carries commit ids and a ref name,
//! never a URL or a credential.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A publish named a session other than the caller.
pub const PUBLISH_FOREIGN_SESSION: &str = "publish_source_foreign_session";
/// The caller has no live sandbox custody to publish from.
pub const PUBLISH_NO_SANDBOX: &str = "publish_source_no_sandbox";
/// Another publish of the caller's sandbox is still running (hub #7188 W2):
/// retryable, once that publish returns.
pub const PUBLISH_BUSY: &str = "publish_source_busy";
pub const PUBLISH_NO_PREDECESSOR: &str = "publish_source_no_predecessor";
pub const PUBLISH_PREDECESSOR_BRANCH_GONE: &str = "publish_source_predecessor_branch_gone";
pub const PUBLISH_PREDECESSOR_TIP_MOVED: &str = "publish_source_predecessor_tip_moved";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPublishSourceRequestV1 {
    /// Optional; when present it must be the caller's own session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<Uuid>,
    /// #8741: push to the branch the caller's predecessor published (fast-forward only) instead of the caller's own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continue_predecessor: bool,
}

impl AgentPublishSourceRequestV1 {
    /// # Errors
    /// A nil `source_session_id`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.source_session_id.is_some_and(|id| id.is_nil()) {
            return Err("publish_source_invalid_request");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPublishSourceResultV1 {
    /// The sandbox `HEAD` that was published.
    pub commit: String,
    /// The remote branch written, `refs/heads/seed/<id>`.
    pub remote_ref: String,
    /// What `origin` advertises for `remote_ref` after the push; equals
    /// `commit`.
    pub remote_tip: String,
    /// False when `origin` already held `commit`.
    pub updated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_carries_only_the_callers_own_session_and_refuses_any_other_field() {
        let own = Uuid::new_v4();
        let ok: AgentPublishSourceRequestV1 =
            serde_json::from_value(serde_json::json!({"source_session_id": own})).unwrap();
        assert_eq!(ok.source_session_id, Some(own));
        assert!(ok.validate().is_ok());
        assert!(AgentPublishSourceRequestV1::default().validate().is_ok());
        for field in ["ref", "branch", "remote", "url", "force", "commit"] {
            let refused = serde_json::from_value::<AgentPublishSourceRequestV1>(
                serde_json::json!({ field: "x" }),
            );
            assert!(refused.is_err(), "{field} must not be a request field");
        }
        let nil = AgentPublishSourceRequestV1 {
            source_session_id: Some(Uuid::nil()),
            continue_predecessor: false,
        };
        assert!(nil.validate().is_err());
    }

    #[test]
    fn continue_predecessor_is_an_opt_in_flag_and_adds_no_other_target_8741() {
        let default: AgentPublishSourceRequestV1 =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!default.continue_predecessor);
        assert_eq!(
            serde_json::to_value(&default).unwrap(),
            serde_json::json!({})
        );
        let asked: AgentPublishSourceRequestV1 =
            serde_json::from_value(serde_json::json!({"continue_predecessor": true})).unwrap();
        assert!(asked.continue_predecessor && asked.validate().is_ok());
        assert_eq!(
            serde_json::to_value(&asked).unwrap(),
            serde_json::json!({"continue_predecessor": true})
        );
        assert!(
            serde_json::from_value::<AgentPublishSourceRequestV1>(
                serde_json::json!({"predecessor_branch": "seed/x"})
            )
            .is_err()
        );
    }
}
