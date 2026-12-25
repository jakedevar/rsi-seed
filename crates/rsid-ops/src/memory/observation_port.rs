// #7754: the observation extractor reads the harness through `rsid`'s memory LLM router, so `rsid` installs it.
use crate::bus::EventBus;
use crate::config::RuntimeConfig;
use crate::error::{DaemonError, Result};
use crate::store::Store;
use rsi_common::types::{ConversationEvent, Observation};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

pub type ExtractFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<Observation>>> + Send + 'a>>;

#[derive(Clone, Copy)]
pub struct ObservationPort {
    pub extract_observations: for<'a> fn(
        &'a Arc<rsid_core::store_lock::Mutex<Store>>,
        &'a Arc<EventBus>,
        Uuid,
        Option<Uuid>,
        &'a str,
        &'a [ConversationEvent],
        usize,
        usize,
        &'a Arc<RuntimeConfig>,
    ) -> ExtractFuture<'a>,
}

static PORT: OnceLock<ObservationPort> = OnceLock::new();

pub fn install(port: ObservationPort) {
    let _ = PORT.set(port);
}

pub fn installed() -> Option<ObservationPort> {
    PORT.get().copied()
}

#[allow(clippy::too_many_arguments)]
pub async fn extract_observations(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    event_bus: &Arc<EventBus>,
    session_id: Uuid,
    project_id: Option<Uuid>,
    query: &str,
    events: &[ConversationEvent],
    min_events: usize,
    max_input_chars: usize,
    runtime_config: &Arc<RuntimeConfig>,
) -> Result<Vec<Observation>> {
    let port = installed().ok_or_else(|| {
        DaemonError::Process(
            "observation port is not installed: call rsid::jobs_ports::install()".to_string(),
        )
    })?;
    (port.extract_observations)(
        store,
        event_bus,
        session_id,
        project_id,
        query,
        events,
        min_events,
        max_input_chars,
        runtime_config,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn extraction_without_an_installed_port_is_refused() {
        assert!(installed().is_none());
        let store = Arc::new(rsid_core::store_lock::Mutex::new(
            Store::open_in_memory().expect("store"),
        ));
        let runtime = Arc::new(RuntimeConfig::from_config(
            &crate::config::Config::from_env(),
        ));
        let refusal = extract_observations(
            &store,
            &Arc::new(EventBus::new(8)),
            Uuid::new_v4(),
            None,
            "query",
            &[],
            0,
            1,
            &runtime,
        )
        .await
        .expect_err("no port is installed in this crate's tests");
        assert!(refusal.to_string().contains("not installed"), "{refusal}");
    }
}
