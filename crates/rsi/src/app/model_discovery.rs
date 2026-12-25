//! Background `DiscoverModels` reads for the model pickers, and what the
//! operator is told when one fails or comes back degraded.

use super::App;
use crate::client::{ClientError, DaemonClient};
use rsi_common::model_utils::DiscoveredModels;
use rsi_common::types::SessionProvider;
use std::path::PathBuf;

/// What a model discovery that did not come back clean tells the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelDiscoveryNotice {
    /// The read failed; the picker shows the built-in list instead.
    Failed(String),
    /// The daemon answered with a list it marks degraded.
    Degraded(String),
}

/// The line for a failed read. A daemon that does not serve `DiscoverModels`
/// is no failure: the built-in list is its catalog and nothing is said.
fn failed_notice(provider: SessionProvider, error: &ClientError) -> Option<ModelDiscoveryNotice> {
    if error.is_method_not_found() {
        return None;
    }
    Some(ModelDiscoveryNotice::Failed(format!(
        "{} model discovery failed: {error}. Showing the built-in model list",
        App::provider_label(provider)
    )))
}

/// The line for an answer the daemon marks degraded, with its reason code and
/// the list it sent instead of a live one.
fn degraded_notice(
    provider: SessionProvider,
    models: &DiscoveredModels,
) -> Option<ModelDiscoveryNotice> {
    if !models.degraded {
        return None;
    }
    Some(ModelDiscoveryNotice::Degraded(format!(
        "{} model list is degraded ({}): showing the daemon's {} list",
        App::provider_label(provider),
        models.degraded_reason.as_deref().unwrap_or("probe_failed"),
        models.source.as_deref().unwrap_or("fallback")
    )))
}

/// One `DiscoverModels` with capabilities over its own connection. A failed
/// connect or read answers the built-in list of `provider` with a notice.
pub(crate) async fn discover_models_or_builtin(
    socket_path: PathBuf,
    provider: SessionProvider,
) -> (DiscoveredModels, Option<ModelDiscoveryNotice>) {
    let mut client = DaemonClient::new(socket_path);
    let answer = match client.connect().await {
        Ok(()) => client.discover_models_with_capabilities(provider).await,
        Err(error) => Err(error),
    };
    match answer {
        Ok(models) => {
            let notice = degraded_notice(provider, &models);
            (models, notice)
        }
        Err(error) => (
            DiscoveredModels {
                models: crate::app::models_for_provider(provider),
                ..Default::default()
            },
            failed_notice(provider, &error),
        ),
    }
}

/// One plain `DiscoverModels` (model rows only) over its own connection, with
/// the same built-in list and notice on a failure.
pub(crate) async fn discover_model_rows_or_builtin(
    socket_path: PathBuf,
    provider: SessionProvider,
) -> (Vec<(String, String)>, Option<ModelDiscoveryNotice>) {
    let mut client = DaemonClient::new(socket_path);
    let answer = match client.connect().await {
        Ok(()) => client.discover_models(provider).await,
        Err(error) => Err(error),
    };
    match answer {
        Ok(models) => (models, None),
        Err(error) => (
            crate::app::models_for_provider(provider),
            failed_notice(provider, &error),
        ),
    }
}

impl App {
    /// Show what a background model discovery reported; a clean answer shows
    /// nothing. The answer arrives between key presses, so a notice asks for
    /// a redraw itself.
    pub(crate) fn show_model_discovery_notice(&mut self, notice: Option<ModelDiscoveryNotice>) {
        match notice {
            Some(ModelDiscoveryNotice::Failed(line)) => self.notify_error(line),
            Some(ModelDiscoveryNotice::Degraded(line)) => self.notify(line),
            None => return,
        }
        self.mark_dirty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// A stub socket that answers every request with `reply`: `Ok` is the
    /// result, `Err` the JSON-RPC error object. Returns the methods it saw.
    fn serve(
        reply: Result<Value, Value>,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let directory = crate::test_support::socket_tempdir().expect("socket directory");
        let socket_path = directory.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let served = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).expect("request");
                    let method = request["method"].as_str().expect("method").to_owned();
                    served.lock().expect("seen").push(method);
                    let mut response = json!({"jsonrpc": "2.0", "id": request["id"]});
                    match &reply {
                        Ok(result) => response["result"] = result.clone(),
                        Err(error) => response["error"] = error.clone(),
                    }
                    if writer
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        });
        (directory, socket_path, seen)
    }

    fn app() -> App {
        crate::app::app_test_helpers::with_session_list(0)
    }

    fn toasts(app: &App) -> Vec<String> {
        crate::app::app_test_helpers::notification_texts(app)
    }

    #[tokio::test]
    async fn a_failed_discovery_shows_a_notice_and_the_built_in_list() {
        let provider = SessionProvider::Claude;
        let (_directory, socket_path, seen) = serve(Err(
            json!({"code": -32603, "message": "provider probe failed"}),
        ));

        let (models, notice) = discover_models_or_builtin(socket_path.clone(), provider).await;
        assert_eq!(models.models, crate::app::models_for_provider(provider));
        let mut shown = app();
        shown.show_model_discovery_notice(notice);
        assert_eq!(
            toasts(&shown),
            [
                "Claude model discovery failed: RPC error (-32603): provider probe failed. Showing the built-in model list"
            ]
        );

        let (rows, notice) = discover_model_rows_or_builtin(socket_path, provider).await;
        assert_eq!(rows, crate::app::models_for_provider(provider));
        let mut shown = app();
        shown.show_model_discovery_notice(notice);
        assert_eq!(
            toasts(&shown),
            [
                "Claude model discovery failed: RPC error (-32603): provider probe failed. Showing the built-in model list"
            ]
        );
        assert_eq!(
            *seen.lock().expect("seen"),
            ["DiscoverModels", "DiscoverModels"]
        );
    }

    #[tokio::test]
    async fn a_daemon_that_cannot_be_reached_shows_a_notice_too() {
        let directory = crate::test_support::socket_tempdir().expect("socket directory");
        let (models, notice) =
            discover_models_or_builtin(directory.path().join("none.sock"), SessionProvider::Claude)
                .await;
        assert_eq!(
            models.models,
            crate::app::models_for_provider(SessionProvider::Claude)
        );
        let Some(ModelDiscoveryNotice::Failed(line)) = notice else {
            panic!("a failed connect is reported: {notice:?}");
        };
        assert!(
            line.starts_with("Claude model discovery failed: ")
                && line.ends_with(". Showing the built-in model list"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn a_degraded_answer_shows_its_reason_and_keeps_the_daemons_list() {
        let (_directory, socket_path, _seen) = serve(Ok(json!({
            "models": [["claude-opus-5", "Opus 5"]],
            "source": "bundled",
            "degraded": true,
            "degraded_reason": "probe_timeout",
        })));
        let (models, notice) =
            discover_models_or_builtin(socket_path, SessionProvider::Claude).await;
        assert_eq!(
            models.models,
            [("claude-opus-5".to_string(), "Opus 5".to_string())]
        );
        let mut shown = app();
        shown.show_model_discovery_notice(notice);
        assert_eq!(
            toasts(&shown),
            ["Claude model list is degraded (probe_timeout): showing the daemon's bundled list"]
        );
    }

    #[tokio::test]
    async fn a_clean_answer_and_method_not_found_show_nothing() {
        let provider = SessionProvider::Claude;
        let (_directory, socket_path, _seen) = serve(Ok(json!({
            "models": [["claude-opus-5", "Opus 5"]],
            "source": "live",
        })));
        let (models, notice) = discover_models_or_builtin(socket_path, provider).await;
        assert_eq!(models.models.len(), 1);
        assert_eq!(notice, None);

        let (_directory, socket_path, seen) =
            serve(Err(json!({"code": -32601, "message": "Method not found"})));
        let (models, notice) = discover_models_or_builtin(socket_path.clone(), provider).await;
        assert_eq!(models.models, crate::app::models_for_provider(provider));
        assert_eq!(notice, None, "an unserved method is not a failure");
        let (rows, notice) = discover_model_rows_or_builtin(socket_path, provider).await;
        assert_eq!(rows, crate::app::models_for_provider(provider));
        assert_eq!(notice, None);
        let mut shown = app();
        shown.show_model_discovery_notice(None);
        assert_eq!(toasts(&shown), Vec::<String>::new());
        assert_eq!(
            *seen.lock().expect("seen"),
            ["DiscoverModels"],
            "the refusal is remembered and not asked again"
        );
    }

    #[test]
    fn a_discovery_notice_asks_for_a_redraw_and_a_clean_answer_does_not() {
        let mut shown = app();
        shown.needs_redraw = false;
        shown.show_model_discovery_notice(None);
        assert!(!shown.needs_redraw, "nothing to draw for a clean answer");

        let degraded =
            "Claude model list is degraded (probe timed out): showing the daemon's cached list";
        shown.show_model_discovery_notice(Some(ModelDiscoveryNotice::Degraded(degraded.into())));
        assert!(shown.needs_redraw, "a degraded list is drawn at once");
        assert_eq!(toasts(&shown), [degraded]);

        let mut shown = app();
        shown.needs_redraw = false;
        let failed =
            "Claude model discovery failed: daemon unavailable. Showing the built-in model list";
        shown.show_model_discovery_notice(Some(ModelDiscoveryNotice::Failed(failed.into())));
        assert!(shown.needs_redraw, "a failed discovery is drawn at once");
        assert_eq!(toasts(&shown), [failed]);
    }
}
