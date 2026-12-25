//! The memory LLM target and the route port the moved dreamer reads (#6891).
//!
//! [`MemoryLlmTarget`] is plain data; `rsid::memory::llm` re-exports it at its
//! old path. Resolving a target to its provider and backend labels, and running
//! it, go through the session harness, which stays in `rsid`. So `rsid` hands
//! those three functions down once at startup (`rsid::jobs_ports::install`,
//! before any daemon loop); a read before that install is an error, never a
//! silent default.

use crate::error::{DaemonError, Result};
use rsi_common::types::SessionProvider;
use rsid_store::model_control::AdmissionPermit;
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct MemoryLlmTarget {
    pub provider: SessionProvider,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
}

impl std::fmt::Debug for MemoryLlmTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemoryLlmTarget")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl MemoryLlmTarget {
    /// Whether the helper dispatches to an explicit endpoint (#6984): the same
    /// normalization Harness dispatch uses, so its resource gate bills the host
    /// the call reaches.
    pub fn has_explicit_endpoint(&self) -> bool {
        rsi_common::bedrock_model::HarnessDispatch::explicit_endpoint(self.base_url.as_deref())
            .is_some()
    }
}

/// The future of one [`MemoryLlmPort::generate_text_cancellable`] call.
pub type GenerateFuture<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

/// `rsid::memory::llm`'s router, as the dreamer calls it.
#[derive(Clone, Copy)]
pub struct MemoryLlmPort {
    pub provider_label: fn(&MemoryLlmTarget) -> Result<String>,
    pub backend_label: fn(&MemoryLlmTarget) -> Result<&'static str>,
    pub generate_text_cancellable: for<'a> fn(
        &'a AdmissionPermit,
        &'a MemoryLlmTarget,
        &'a str,
        u32,
        &'a str,
        &'a CancellationToken,
    ) -> GenerateFuture<'a>,
}

static PORT: OnceLock<MemoryLlmPort> = OnceLock::new();

/// Install the router. The first install wins; a repeat is a no-op.
pub fn install(port: MemoryLlmPort) {
    let _ = PORT.set(port);
}

/// The installed router, if `rsid` has installed one.
pub fn installed() -> Option<MemoryLlmPort> {
    PORT.get().copied()
}

fn port() -> Result<MemoryLlmPort> {
    installed().ok_or_else(|| {
        DaemonError::Process(
            "memory LLM port is not installed: call rsid::jobs_ports::install()".to_string(),
        )
    })
}

/// `rsid::memory::llm::provider_label` through the installed port.
pub fn provider_label(target: &MemoryLlmTarget) -> Result<String> {
    (port()?.provider_label)(target)
}

/// `rsid::memory::llm::backend_label` through the installed port.
pub fn backend_label(target: &MemoryLlmTarget) -> Result<&'static str> {
    (port()?.backend_label)(target)
}

/// `rsid::memory::llm::generate_text_cancellable` through the installed port.
pub async fn generate_text_cancellable(
    permit: &AdmissionPermit,
    target: &MemoryLlmTarget,
    prompt: &str,
    max_tokens: u32,
    purpose: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    (port()?.generate_text_cancellable)(permit, target, prompt, max_tokens, purpose, cancel).await
}

/// A router for this crate's own tests. It labels the dreamer fixtures' targets
/// the way `rsid::memory::llm` does (`rsid` pins the installed port against the
/// real router) and executes nothing: the fixtures supply their own backend.
#[cfg(test)]
pub(crate) mod test_port {
    use super::*;

    fn route(target: &MemoryLlmTarget) -> (&'static str, &'static str) {
        match target.base_url.as_deref().map(str::trim) {
            Some(url) if !url.is_empty() => {
                let local = ["://localhost", "://127.0.0.1", "://[::1]"]
                    .iter()
                    .any(|host| url.contains(host));
                if local {
                    ("Local", "openai_compatible_local")
                } else {
                    ("Remote", "openai_compatible_api")
                }
            }
            _ => match target.provider {
                SessionProvider::Claude => ("Claude", "claude_cli"),
                SessionProvider::Codex => ("Codex", "codex_cli"),
                _ => ("Local", "ollama"),
            },
        }
    }

    /// Install the test router (idempotent).
    pub(crate) fn install() {
        super::install(MemoryLlmPort {
            provider_label: |target| Ok(route(target).0.to_string()),
            backend_label: |target| Ok(route(target).1),
            generate_text_cancellable: |_, _, _, _, _, _| {
                Box::pin(async {
                    Err(DaemonError::Process(
                        "the test memory LLM port executes nothing".to_string(),
                    ))
                })
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(provider: SessionProvider, base_url: Option<&str>) -> MemoryLlmTarget {
        MemoryLlmTarget {
            provider,
            model: "qwen3:14b".to_string(),
            base_url: base_url.map(str::to_string),
            api_key: Some("test-key".to_string()),
        }
    }

    #[test]
    fn debug_redacts_the_api_key() {
        let shown = format!("{:?}", target(SessionProvider::Local, None));
        assert!(shown.contains("api_key: Some(\"<redacted>\")"), "{shown}");
        assert!(shown.contains("model: \"qwen3:14b\""), "{shown}");
    }

    #[test]
    fn reads_go_through_the_installed_router() {
        test_port::install();
        assert!(installed().is_some());
        let local = target(SessionProvider::Local, None);
        assert_eq!(provider_label(&local).expect("provider label"), "Local");
        assert_eq!(backend_label(&local).expect("backend label"), "ollama");
        let remote = target(
            SessionProvider::Claude,
            Some("https://api.anthropic.com/v1/messages"),
        );
        assert_eq!(provider_label(&remote).expect("provider label"), "Remote");
        assert_eq!(
            backend_label(&remote).expect("backend label"),
            "openai_compatible_api"
        );
    }
}
