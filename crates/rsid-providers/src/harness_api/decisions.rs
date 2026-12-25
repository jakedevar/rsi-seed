use crate::config::RuntimeConfig;
use crate::decisions::{POLICY_CHANGED, SendToken};
use crate::error::{DaemonError, Result};
use crate::harness_api::api_key::ApiCredential;
use crate::harness_api::bounded_body;
use rsi_common::decision::{DecisionEndpoint, DecisionsResponse};
use rsid_store::model_control::ModelExecutionCapability;
use rsid_store::model_control::registry::RuntimeExecutionRoute;
use std::future::poll_fn;
use std::task::Poll;
use std::time::Duration;

pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ANSWER_BYTES: usize = 64 * 1024;

pub struct DecisionsClient {
    http: reqwest::Client,
    url: String,
    pub(crate) credential: ApiCredential,
}

impl DecisionsClient {
    /// # Errors
    /// The HTTP client cannot be built.
    pub fn for_endpoint(endpoint: &DecisionEndpoint) -> Result<Self> {
        // #7218: the redacted state is sent only to the configured URL, never to a redirect.
        let builder =
            rsi_common::http_client::Client::builder().redirect(reqwest::redirect::Policy::none());
        let (builder, credential) = match endpoint {
            DecisionEndpoint::Unset => {
                return Err(DaemonError::Process(
                    rsi_common::decision::ENDPOINT_UNSET.into(),
                ));
            }
            DecisionEndpoint::OpenRouter => (
                builder,
                ApiCredential::for_slot_only(crate::vault::Slot::Openrouter),
            ),
            // #7218: a loopback state must not leave the host through a proxy.
            DecisionEndpoint::Local(_) => (builder.no_proxy(), ApiCredential::None),
        };
        let http = builder
            .build()
            .map_err(|error| DaemonError::Process(error.to_string()))?;
        Ok(Self {
            http,
            url: endpoint.url().to_string(),
            credential,
        })
    }

    /// # Errors
    /// The failure code the decision log records.
    pub async fn decide(
        &self,
        staged: (Vec<u8>, Option<crate::vault::SecretString>),
        execution: ModelExecutionCapability,
        _token: SendToken,
        (config, revision): (&RuntimeConfig, u64),
    ) -> std::result::Result<DecisionsResponse, &'static str> {
        let response = tokio::time::timeout(CALL_TIMEOUT, async {
            let mut request = std::pin::pin!(self.send_request(staged, execution));
            let mut undispatched = Some(revision);
            let response = poll_fn(|context| {
                let mut poll = || request.as_mut().poll(context).map_err(|_| "transport");
                // #8265: only the first HTTP poll is ordered against settings publication.
                match undispatched.take() {
                    Some(revision) => config
                        .dispatch_duplicate_decision(revision, poll)
                        .unwrap_or(Poll::Ready(Err(POLICY_CHANGED))),
                    None => poll(),
                }
            })
            .await?;
            if !response.status().is_success() {
                return Err("http_status");
            }
            let body = bounded_body::read_capped(response.bytes_stream(), MAX_ANSWER_BYTES).await;
            if body.truncated {
                return Err("answer_too_large");
            }
            serde_json::from_slice(&body.bytes).map_err(|_| "invalid_response")
        })
        .await;
        response.unwrap_or(Err("timeout"))
    }

    async fn send_request(
        &self,
        (body, credential): (Vec<u8>, Option<crate::vault::SecretString>),
        execution: ModelExecutionCapability,
    ) -> Result<reqwest::Response> {
        let mut req = self
            .http
            .post(&self.url)
            .header("content-type", "application/json")
            .body(body)
            .timeout(CALL_TIMEOUT);
        if let Some(key) = credential {
            req = req.bearer_auth(key.expose());
        }
        execution
            .bind_http(RuntimeExecutionRoute::DecisionsHttp, req)
            .send("Decisions")
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_openrouter_gets_a_credential_and_only_from_its_own_slot() {
        let hosted = DecisionsClient::for_endpoint(&DecisionEndpoint::OpenRouter).unwrap();
        assert_eq!(hosted.url, rsi_common::decision::OPENROUTER_DECISIONS_URL);
        assert!(matches!(
            hosted.credential,
            ApiCredential::VaultSlotOnly {
                slot: crate::vault::Slot::Openrouter,
                ..
            }
        ));
        let local = "http://127.0.0.1:8080/api/alpha/decisions";
        let client = DecisionsClient::for_endpoint(&DecisionEndpoint::Local(local.into())).unwrap();
        assert_eq!(client.url, local);
        assert!(matches!(client.credential, ApiCredential::None));
    }
}
