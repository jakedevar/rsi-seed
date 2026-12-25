//! Creation and active-session usage for the policy editor header (#674).
//!
//! Sessions created in the rolling window (#3416) against `max_created_sessions` (the count the
//! daemon's admission gate charges) and the active cohort, loaded in the
//! background from operator Inspect Resources so opening Policy never blocks.
use super::{PolicyState, catalog};
use crate::{client::DaemonClient, types::OverlayState};
use rsi_common::harness_manager_v2::{
    AgentManagerInspectRequestV2, GetHarnessManagerStateRequestV2, ManagerInspectSectionV2,
    ManagerInspectionV2, ManagerLaunchChoiceV2,
};
use std::path::PathBuf;
use tokio::{
    sync::oneshot::{self, error::RecvError},
    task::JoinHandle,
};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub struct CreationUsage {
    pub created: i64,
    pub created_limit: Option<i64>,
    pub created_remaining: Option<i64>,
    /// #3416: the rolling window the count covers, in hours.
    pub window_hours: Option<u16>,
    /// #3416: when the next creation leaves the window (RFC3339).
    pub next_free_at: Option<String>,
    /// #3416: every charged creation ever (informational).
    pub lifetime_total: Option<i64>,
    pub active: i64,
    /// #3417: each operator provider grant with its live spend.
    pub grants: Vec<rsi_common::provider_grant::ProviderGrantStatusV1>,
    /// #3417: the daemon setting `bench.enabled`.
    pub bench_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UsageView {
    Loading,
    Loaded(CreationUsage),
    Failed(String),
    /// The snapshot belonged to a previous appointment scope and was
    /// discarded; it is never shown against the new scope.
    Stale(&'static str),
}

/// Reads the manager-wide `resources` row of an Inspect Resources page.
///
/// # Errors
/// Returns a display reason when the row is missing, unknown, or lacks usage.
pub fn usage_from_resources(page: &ManagerInspectionV2) -> Result<CreationUsage, String> {
    let row = page
        .rows
        .iter()
        .find(|row| row["type"] == "resources")
        .ok_or("Resources row unavailable")?;
    if row["state"] == "unknown" {
        return Err(row["reason"]
            .as_str()
            .unwrap_or("Resources unknown")
            .to_string());
    }
    let created = &row["created_sessions"];
    Ok(CreationUsage {
        created: created["used"]
            .as_i64()
            .ok_or("Resources row has no created_sessions")?,
        created_limit: created["limit"].as_i64(),
        created_remaining: created["remaining"].as_i64(),
        window_hours: created["window_hours"]
            .as_u64()
            .and_then(|h| u16::try_from(h).ok()),
        next_free_at: created["next_free_at"].as_str().map(str::to_string),
        lifetime_total: created["lifetime_total"].as_i64(),
        active: row["active_sessions"]
            .as_i64()
            .ok_or("Resources row has no active_sessions")?,
        grants: serde_json::from_value(row["provider_grants"].clone()).unwrap_or_default(),
        bench_enabled: row["bench_enabled"].as_bool(),
    })
}

impl UsageView {
    /// Header line. `created_limit` is a quota saved or reloaded after the
    /// snapshot (so a save shows the new cap at once); otherwise the daemon's
    /// reported limit. Remaining is recomputed from it. `active_limit` is the
    /// saved active session limit.
    #[must_use]
    pub fn render(
        &self,
        created_limit: Option<u16>,
        active_limit: u16,
        refreshing: bool,
    ) -> String {
        match self {
            Self::Loading => "Usage: loading · 5 refreshes".into(),
            Self::Loaded(u) => {
                let limit = created_limit.map(i64::from).or(u.created_limit);
                let created = limit.map_or_else(
                    || {
                        // A window-less count is the lifetime count (#3418).
                        let kind = if u.window_hours.is_some() {
                            ""
                        } else {
                            " (lifetime)"
                        };
                        format!("{} created{kind} · no saved quota", u.created)
                    },
                    |limit| match u.window_hours {
                        // #3416: say what the quota means: a rolling window
                        // that refills, with the lifetime total beside it.
                        Some(hours) => format!(
                            "{} · {} left{}",
                            rsi_common::manager_budget::creation_window_summary(
                                u.created,
                                limit,
                                hours,
                                u.next_free_at.as_deref(),
                            ),
                            (limit - u.created).max(0),
                            u.lifetime_total
                                .map_or_else(String::new, |n| format!(" · {n} ever")),
                        ),
                        None => format!(
                            "{}/{limit} created (lifetime) · {} left",
                            u.created,
                            (limit - u.created).max(0)
                        ),
                    },
                );
                format!(
                    "Usage: sessions {created} · active {}/{active_limit}{}",
                    u.active,
                    if refreshing { " · refreshing" } else { "" }
                )
            }
            Self::Failed(error) => format!("Usage unavailable: {error} · 5 refreshes"),
            Self::Stale(reason) => format!("Usage: {reason} · 5 refreshes"),
        }
    }
}

pub struct UsageRequest {
    pub receiver: oneshot::Receiver<Result<CreationUsage, String>>,
    /// `PolicyState::usage_generation` when the request started (K15B-1-RACE).
    pub generation: u64,
    task: JoinHandle<()>,
}
impl Drop for UsageRequest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts one background Inspect Resources read on its own connection.
#[must_use]
pub fn request_usage(socket: PathBuf, project_id: Uuid) -> UsageRequest {
    let (send, receiver) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut client = DaemonClient::new(socket);
        let outcome = match client.connect().await {
            Ok(()) => client
                .get_harness_manager_state(GetHarnessManagerStateRequestV2 {
                    project_id,
                    query: AgentManagerInspectRequestV2 {
                        section: ManagerInspectSectionV2::Resources,
                        ..Default::default()
                    },
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|page| usage_from_resources(&page)),
            Err(e) => Err(e.to_string()),
        };
        let _ = send.send(outcome);
    });
    UsageRequest {
        receiver,
        generation: 0,
        task,
    }
}

impl PolicyState {
    /// (Re)loads usage in the background; a loaded value stays visible until
    /// the fresh one arrives. Dropping a prior request aborts it.
    pub fn start_usage(&mut self, socket: PathBuf) {
        if matches!(self.usage, UsageView::Failed(_) | UsageView::Stale(_)) {
            self.usage = UsageView::Loading;
        }
        self.usage_request = None;
        let mut request = request_usage(socket.clone(), self.config.project_id);
        request.generation = self.usage_generation;
        self.usage_request = Some(request);
        // #7250: the parent grant the PM grant may narrow, read beside usage.
        self.ancestor_request = Some(request_ancestor_launches(
            socket.clone(),
            self.config.project_id,
        ));
        self.usage_socket = Some(socket);
    }
    /// A save or same-scope reload makes every in-flight snapshot older than
    /// the quota now shown; only a request started after this is applied.
    pub const fn bump_usage_generation(&mut self) {
        self.usage_generation = self.usage_generation.wrapping_add(1);
    }
    /// Reload keeps the usage view and any in-flight request of the state it
    /// replaces only when the appointment scope is unchanged. Counts from a
    /// previous scope are discarded (the old request is dropped, aborting it)
    /// and marked stale until `5` refetches them.
    pub fn adopt_usage(&mut self, previous: &mut Self) {
        let same_scope = previous.config.project_id == self.config.project_id
            && previous.config.manager_session_id == self.config.manager_session_id
            && previous.config.row_version == self.config.row_version;
        self.usage_socket.clone_from(&previous.usage_socket);
        self.usage_generation = previous.usage_generation;
        // #7250: the ancestor grants are per project; a reload keeps them.
        if previous.config.project_id == self.config.project_id {
            self.ancestor_launches = previous.ancestor_launches.take();
            self.ancestor_request = previous.ancestor_request.take();
        }
        if same_scope {
            self.usage = std::mem::replace(&mut previous.usage, UsageView::Loading);
            self.usage_request = previous.usage_request.take();
            // The reloaded policy is newer than the kept snapshot and than any
            // retained in-flight request.
            self.usage_quota = self.saved.as_ref().map(|p| p.policy.max_created_sessions);
            self.bump_usage_generation();
        } else {
            self.usage = UsageView::Stale("scope changed");
            self.usage_request = None;
        }
    }
    pub fn apply_usage(&mut self, result: Result<Result<CreationUsage, String>, RecvError>) {
        let generation = self.usage_request.take().map(|r| r.generation);
        if generation.is_some_and(|g| g < self.usage_generation) {
            // Started before a save or reload: drop it, keep the saved quota,
            // and fetch a snapshot that postdates the change.
            if let Some(socket) = self.usage_socket.clone() {
                self.start_usage(socket);
            }
            return;
        }
        // A current snapshot carries the daemon's current limit.
        self.usage_quota = None;
        self.usage = match result {
            Ok(Ok(usage)) => UsageView::Loaded(usage),
            Ok(Err(error)) => UsageView::Failed(error),
            Err(_) => UsageView::Failed("request ended".into()),
        };
    }
    /// #7250: the background ancestor read finished. Display only: a
    /// request that ended without an answer keeps the last known value.
    pub fn apply_ancestors(
        &mut self,
        result: Result<Option<Vec<ManagerLaunchChoiceV2>>, RecvError>,
    ) {
        self.ancestor_request = None;
        if let Ok(launches) = result {
            self.ancestor_launches = launches;
        }
    }
    #[must_use]
    pub fn usage_summary(&self) -> String {
        self.usage.render(
            self.usage_quota,
            self.opened_draft.max_active_sessions,
            self.usage_request.is_some(),
        )
    }
}

/// One policy-editor background result: a launch catalog, usage, or (#7250)
/// the ancestor grants' launches.
pub enum PolicyAsyncResult {
    Catalog(Result<catalog::ManagerCatalogResult, RecvError>),
    Usage(Result<Result<CreationUsage, String>, RecvError>),
    Ancestors(Result<Option<Vec<ManagerLaunchChoiceV2>>, RecvError>),
}

/// Awaits whichever policy-owned background request finishes first.
pub async fn next_result(overlay: &mut OverlayState) -> PolicyAsyncResult {
    if let OverlayState::HarnessManagerV2(view) = overlay
        && let Some(state) = view.policy.as_mut()
    {
        let catalog = state.catalog_request.as_mut().map(|r| &mut r.receiver);
        let usage = state.usage_request.as_mut().map(|r| &mut r.receiver);
        let ancestors = state.ancestor_request.as_mut().map(|r| &mut r.receiver);
        let (has_catalog, has_usage, has_ancestors) =
            (catalog.is_some(), usage.is_some(), ancestors.is_some());
        if !(has_catalog || has_usage || has_ancestors) {
            return std::future::pending().await;
        }
        // A disabled branch's future is built but never polled.
        return tokio::select! {
            result = async { catalog.expect("guarded").await }, if has_catalog => {
                PolicyAsyncResult::Catalog(result)
            }
            result = async { usage.expect("guarded").await }, if has_usage => {
                PolicyAsyncResult::Usage(result)
            }
            result = async { ancestors.expect("guarded").await }, if has_ancestors => {
                PolicyAsyncResult::Ancestors(result)
            }
        };
    }
    std::future::pending().await
}

pub fn dispatch_result(overlay: &mut OverlayState, result: PolicyAsyncResult) {
    match result {
        PolicyAsyncResult::Catalog(result) => catalog::dispatch_result(overlay, result),
        PolicyAsyncResult::Usage(result) => {
            if let OverlayState::HarnessManagerV2(view) = overlay
                && let Some(state) = view.policy.as_mut()
            {
                state.apply_usage(result);
            }
        }
        PolicyAsyncResult::Ancestors(result) => {
            if let OverlayState::HarnessManagerV2(view) = overlay
                && let Some(state) = view.policy.as_mut()
            {
                state.apply_ancestors(result);
            }
        }
    }
}

/// #7250: one background read of the launches the live ancestor portfolio
/// grants admit for the policy editor's project, on its own connection, so
/// the editor can say when this PM grant narrows its parent grant. A failed
/// read answers `None` (no line); it never blocks the editor.
pub struct AncestorRequest {
    pub receiver: oneshot::Receiver<Option<Vec<ManagerLaunchChoiceV2>>>,
    task: JoinHandle<()>,
}
impl Drop for AncestorRequest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[must_use]
pub fn request_ancestor_launches(socket: PathBuf, project_id: Uuid) -> AncestorRequest {
    let (send, receiver) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut client = DaemonClient::new(socket);
        let launches = match client.connect().await {
            Ok(()) => client
                .list_portfolio_nodes(false)
                .await
                .ok()
                .and_then(|nodes| {
                    rsi_common::grant_layers::ancestor_launches_of(&nodes, project_id)
                }),
            Err(_) => None,
        };
        let _ = send.send(launches);
    });
    AncestorRequest { receiver, task }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::harness_manager_v2::ManagerPolicyV2;
    use rsi_common::types::SessionProvider;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    fn choice(provider: SessionProvider, model: &str) -> ManagerLaunchChoiceV2 {
        ManagerLaunchChoiceV2 {
            provider,
            model: model.into(),
            effort: None,
        }
    }

    /// #7250: the ancestor read asks ListPortfolioNodes on its own connection;
    /// a project no node covers, or a daemon that cannot be reached, answers
    /// `None` (no narrowing line) instead of an error.
    #[tokio::test]
    async fn the_ancestor_read_answers_none_without_a_covering_node() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let path = dir.path().join("ancestors.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            BufReader::new(read).read_line(&mut line).await.unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"].clone(),
                "result": {"nodes": []},
            });
            write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
            request
        });
        let mut request = request_ancestor_launches(path, Uuid::new_v4());
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), &mut request.receiver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer, None);
        assert_eq!(server.await.unwrap()["method"], "ListPortfolioNodes");
        let mut unreachable =
            request_ancestor_launches(dir.path().join("absent.sock"), Uuid::new_v4());
        let answer =
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut unreachable.receiver)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(answer, None);
    }

    /// #7250: an applied ancestor read makes the editor say when its own
    /// list narrows the parent grant; a request that ended without an answer
    /// keeps the line it had.
    #[tokio::test]
    async fn an_applied_ancestor_read_shows_the_pm_grant_narrowing() {
        let opus = choice(SessionProvider::Claude, "claude-opus-5-5");
        let harness = choice(SessionProvider::Harness, "harness-model");
        let mut state = PolicyState::for_test(ManagerPolicyV2 {
            allowed_launches: vec![opus.clone()],
            ..ManagerPolicyV2::default()
        });
        state.start_usage(std::path::PathBuf::from("/nonexistent/rsi-7250.sock"));
        assert!(state.ancestor_request.is_some(), "read beside usage");
        state.apply_ancestors(Ok(Some(vec![opus, harness])));
        assert!(state.ancestor_request.is_none());
        let line = state.parent_narrowing_line().expect("the PM list narrows");
        assert!(
            line.starts_with(
                "PM grant present: narrows its parent grant, removing 1 of 2 entries: \
                 Harness/harness-model/any effort"
            ),
            "{line}"
        );
        let (send, receiver) = oneshot::channel::<Option<Vec<ManagerLaunchChoiceV2>>>();
        drop(send);
        state.apply_ancestors(receiver.await);
        assert_eq!(state.parent_narrowing_line(), Some(line));
    }
}
