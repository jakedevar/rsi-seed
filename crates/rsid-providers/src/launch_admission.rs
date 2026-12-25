//! The model-admission request of a session launch (#9520).
//!
//! Extracted from `rsid`'s `launch_session`, where it was built inline
//! (`crates/rsid/src/session/launch.rs` 7847-7898 at rolling f54825d337, with
//! its helper `launch_owner_from_config`, 3920-3946). The fields and their
//! order are unchanged; what `launch_session` had resolved before it reached
//! this point (the session id, the project, the trigger, the parent and retry
//! invocations) arrives in [`LaunchAdmissionFacts`]. The purpose is the
//! launch configuration's own (`model_invocation_purpose`), as it was there.

use rsi_common::model_control::InvocationOwner;
use rsi_common::types::SessionProvider;
use rsid_store::model_control::{
    ModelAdmissionRequest, explicit_expected_usage, hash_request_fingerprint,
};
use uuid::Uuid;

use crate::claude::LaunchConfig;
use crate::launch_defaults::launch_provider_label;

/// What the caller resolved before it asks for admission.
#[derive(Debug, Clone, Copy)]
pub struct LaunchAdmissionFacts<'a> {
    pub session_id: Uuid,
    pub provider: SessionProvider,
    pub resolved_project_id: Option<Uuid>,
    /// `launch_session` for an operator or agent launch; the caller names any
    /// other source of the launch (`continue_session`, a succession).
    pub trigger: &'a str,
    pub parent_invocation_id: Option<Uuid>,
    pub retry_of_invocation_id: Option<Uuid>,
}

/// The owner a launch's invocation is recorded under: the configuration's
/// own owner, completed from the launch.
pub fn launch_owner_from_config(
    session_id: Uuid,
    project_id: Option<Uuid>,
    config: &LaunchConfig,
) -> InvocationOwner {
    let mut owner = config.model_invocation_owner.clone().unwrap_or_default();
    owner.session_id = Some(session_id);
    if owner.project_id.is_none() {
        owner.project_id = project_id;
    }
    if owner.workflow_id.is_none() {
        owner.workflow_id = config.workflow_id;
    }
    if owner.scheduled_job_id.is_none() {
        owner.scheduled_job_id = config.scheduled_job_id;
    }
    if owner.issue_tracker_id.is_none() {
        owner.issue_tracker_id = config.issue_tracker_id.clone();
    }
    if owner.issue_identifier.is_none() {
        owner.issue_identifier = config.issue_identifier.clone();
    }
    if owner.topology_node_id.is_none() {
        owner.topology_node_id = config.topology_node_id.clone();
    }
    owner
}

/// The admission request of one launch of `config`.
pub fn launch_admission_request(
    config: &LaunchConfig,
    facts: &LaunchAdmissionFacts<'_>,
) -> ModelAdmissionRequest {
    let purpose = config.model_invocation_purpose;
    let provider = facts.provider;
    let session_id = facts.session_id;
    ModelAdmissionRequest {
        explicit_endpoint: rsi_common::bedrock_model::HarnessDispatch::explicit_endpoint(
            config.openai_base_url.as_deref(),
        )
        .is_some(),
        purpose,
        provider: Some(launch_provider_label(provider)),
        model: config.model.clone(),
        backend: Some(launch_provider_label(provider)),
        effort: config.effort.clone(),
        trigger: facts.trigger.to_string(),
        owner: launch_owner_from_config(session_id, facts.resolved_project_id, config),
        dedup_key: Some(
            config
                .model_invocation_dedup_key
                .clone()
                .unwrap_or_else(|| format!("{purpose}:{session_id}")),
        ),
        request_fingerprint: Some(
            config
                .model_invocation_request_fingerprint
                .clone()
                .unwrap_or_else(|| {
                    hash_request_fingerprint(&[
                        purpose.as_str(),
                        &launch_provider_label(provider),
                        config.model.as_deref().unwrap_or(""),
                        &config.query,
                    ])
                }),
        ),
        parent_invocation_id: facts.parent_invocation_id,
        retry_of_invocation_id: facts.retry_of_invocation_id,
        expected_usage: Some(explicit_expected_usage(
            purpose,
            Some(launch_provider_label(provider).as_str()),
            Some(launch_provider_label(provider).as_str()),
            config.model.as_deref(),
        )),
        baseline_input_tokens: 0,
        baseline_output_tokens: 0,
        baseline_cache_creation_tokens: 0,
        baseline_cache_read_tokens: 0,
        baseline_reasoning_tokens: 0,
        baseline_embedding_input_count: 0,
        baseline_wall_time_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::model_control::ModelInvocationPurpose;

    fn facts(session_id: Uuid) -> LaunchAdmissionFacts<'static> {
        LaunchAdmissionFacts {
            session_id,
            provider: SessionProvider::Claude,
            resolved_project_id: None,
            trigger: "launch_session",
            parent_invocation_id: None,
            retry_of_invocation_id: None,
        }
    }

    /// The request `launch_session` built inline, field for field.
    #[test]
    fn a_fresh_launch_asks_under_its_own_purpose_session_and_fingerprint() {
        let session_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let config = LaunchConfig {
            model: Some("fake-model".into()),
            effort: Some("high".into()),
            ..LaunchConfig::for_query("say pong")
        };
        let request = launch_admission_request(
            &config,
            &LaunchAdmissionFacts {
                resolved_project_id: Some(project_id),
                ..facts(session_id)
            },
        );
        let purpose = ModelInvocationPurpose::SessionLaunchFresh;
        assert_eq!(request.purpose, purpose);
        assert_eq!(request.provider.as_deref(), Some("Claude"));
        assert_eq!(request.backend.as_deref(), Some("Claude"));
        assert_eq!(request.model.as_deref(), Some("fake-model"));
        assert_eq!(request.effort.as_deref(), Some("high"));
        assert_eq!(request.trigger, "launch_session");
        assert!(!request.explicit_endpoint);
        assert_eq!(request.owner.session_id, Some(session_id));
        assert_eq!(request.owner.project_id, Some(project_id));
        assert_eq!(
            request.dedup_key.as_deref(),
            Some(format!("{purpose}:{session_id}").as_str())
        );
        assert_eq!(
            request.request_fingerprint,
            Some(hash_request_fingerprint(&[
                purpose.as_str(),
                "Claude",
                "fake-model",
                "say pong"
            ]))
        );
        assert!(request.expected_usage.is_some());
        assert_eq!(request.parent_invocation_id, None);
    }

    /// A configuration that names its own key, fingerprint and owner keeps
    /// them; an explicit endpoint is recorded as one.
    #[test]
    fn the_configurations_own_key_fingerprint_owner_and_endpoint_win() {
        let session_id = Uuid::new_v4();
        let workflow_id = Uuid::new_v4();
        let owner_project = Uuid::new_v4();
        let config = LaunchConfig {
            model_invocation_dedup_key: Some("my-key".into()),
            model_invocation_request_fingerprint: Some("my-print".into()),
            model_invocation_owner: Some(InvocationOwner {
                project_id: Some(owner_project),
                ..InvocationOwner::default()
            }),
            workflow_id: Some(workflow_id),
            openai_base_url: Some("http://127.0.0.1:9/v1".into()),
            model_invocation_purpose: ModelInvocationPurpose::SessionContinueResume,
            ..LaunchConfig::for_query("again")
        };
        let request = launch_admission_request(
            &config,
            &LaunchAdmissionFacts {
                resolved_project_id: Some(Uuid::new_v4()),
                trigger: "continue_session",
                ..facts(session_id)
            },
        );
        assert_eq!(
            request.purpose,
            ModelInvocationPurpose::SessionContinueResume
        );
        assert_eq!(request.trigger, "continue_session");
        assert_eq!(request.dedup_key.as_deref(), Some("my-key"));
        assert_eq!(request.request_fingerprint.as_deref(), Some("my-print"));
        assert_eq!(request.owner.session_id, Some(session_id));
        assert_eq!(request.owner.project_id, Some(owner_project));
        assert_eq!(request.owner.workflow_id, Some(workflow_id));
        assert!(request.explicit_endpoint);
    }
}
