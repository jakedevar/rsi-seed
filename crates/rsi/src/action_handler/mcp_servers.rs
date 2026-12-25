//! Operator-only MCP server configuration actions.

use crate::app::App;
use rsi_common::mcp::{McpCredentialMetadata, ReviewMcpToolCatalogParams};
use rsi_common::mcp_project::{
    ApproveProjectMcpServerParams, ForgetProjectMcpServerParams, ListProjectMcpServersResult,
    RevokeProjectMcpServerParams,
};

use super::daemon_config::require_authoritative_config;

#[allow(clippy::future_not_send)]
pub async fn review_mcp_tool_catalog(app: &mut App, mut params: ReviewMcpToolCatalogParams) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.review_mcp_tool_catalog(params.clone()).await {
        Ok(Some(proposal)) => {
            let Ok(content) = crate::mcp_server_rows::tool_catalog_view(&proposal) else {
                app.notify_error("Could not display the MCP tool catalog");
                return;
            };
            crate::overlay::skill_preview::open_text_preview(
                app,
                "Review MCP tool catalog".into(),
                content,
            );
            params.confirm_proposal = Some(proposal.id);
            app.settings_state.mcp_tool_catalog_confirmation =
                Some((params, chrono::Utc::now().timestamp_millis()));
        }
        Ok(None) if params.confirm_proposal.is_some() => {
            app.notify_success("MCP tool catalog approved. Start a new session for tools whose definitions changed");
        }
        Ok(None) => {
            app.notify("No catalog to review. Start a Harness session to list the server's tools")
        }
        Err(error) => app.notify_error(format!("Could not review MCP tools ({error})")),
    }
}

fn replace_credential(app: &mut App, metadata: McpCredentialMetadata) {
    // #7516: an approved project server holds its credential under its own id.
    let project_server = app
        .cached_project_mcp_servers
        .iter_mut()
        .flat_map(|list| list.servers.iter_mut())
        .find(|server| server.credential.id == metadata.id);
    if let Some(server) = project_server {
        server.credential = metadata;
        return;
    }
    if let Some(list) = app.cached_mcp_servers.as_mut() {
        if let Some(summary) = list
            .servers
            .iter_mut()
            .find(|summary| summary.definition.id == metadata.id)
        {
            summary.credential = metadata;
        }
    }
}

#[allow(clippy::future_not_send)]
pub async fn refresh_mcp_servers(app: &mut App) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.list_mcp_servers().await {
        Ok(result) => app.cached_mcp_servers = Some(result),
        Err(error) => {
            tracing::warn!("Failed to list MCP servers: {}", error);
            app.notify_error(format!("Failed to refresh MCP servers: {error}"));
        }
    }
    refresh_project_mcp_servers(app).await;
}

/// Most scan problems one notification names.
const MAX_ANNOUNCED_SCAN_PROBLEMS: usize = 3;

/// What the scan of the project roots could not use, as one notification
/// line; `None` when every root was read cleanly.
fn scan_problem_notice(result: &ListProjectMcpServersResult) -> Option<String> {
    let problems: Vec<String> = result
        .roots
        .iter()
        .flat_map(|root| {
            root.problems
                .iter()
                .map(move |problem| format!("{}: {problem}", root.project_name))
        })
        .collect();
    if problems.is_empty() {
        return None;
    }
    let named = problems
        .iter()
        .take(MAX_ANNOUNCED_SCAN_PROBLEMS)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    let more = problems.len().saturating_sub(MAX_ANNOUNCED_SCAN_PROBLEMS);
    if more == 0 {
        return Some(format!("Project MCP scan: {named}"));
    }
    Some(format!("Project MCP scan: {named}; and {more} more"))
}

/// Keep the scan for the MCP Servers rows. Its problems are announced when
/// they change, not on every refresh.
fn store_project_mcp_servers(app: &mut App, result: ListProjectMcpServersResult) {
    let previous = app
        .cached_project_mcp_servers
        .as_ref()
        .and_then(scan_problem_notice);
    let notice = scan_problem_notice(&result).filter(|notice| previous.as_ref() != Some(notice));
    app.cached_project_mcp_servers = Some(result);
    if let Some(notice) = notice {
        app.notify(notice);
    }
}

/// #7516: the read-only scan of what the project roots declare.
#[allow(clippy::future_not_send)]
async fn refresh_project_mcp_servers(app: &mut App) {
    match app.client.list_project_mcp_servers().await {
        Ok(result) => store_project_mcp_servers(app, result),
        Err(error) => {
            tracing::warn!("Failed to list project MCP servers: {}", error);
            app.notify_error(format!("Failed to scan project MCP servers: {error}"));
        }
    }
}

/// #7516: approve the exact definition the operator confirmed. The list is
/// read again either way: a refusal means the project's definition moved on.
#[allow(clippy::future_not_send)]
pub async fn approve_project_mcp_server(app: &mut App, params: ApproveProjectMcpServerParams) {
    if !require_authoritative_config(app) {
        return;
    }
    let name = params.name.clone();
    match app.client.approve_project_mcp_server(params).await {
        Ok(_) => app.notify_success(format!(
            "Approved project MCP server {name}; new sessions of the project start it"
        )),
        Err(error) => {
            tracing::warn!("Failed to approve project MCP server: {}", error);
            app.notify_error(format!(
                "Failed to approve project MCP server {name}: {error}"
            ));
        }
    }
    refresh_project_mcp_servers(app).await;
}

/// #7516: withdraw one project's approval; the server stops until it is
/// approved again.
#[allow(clippy::future_not_send)]
pub async fn revoke_project_mcp_server_approval(
    app: &mut App,
    params: RevokeProjectMcpServerParams,
) {
    if !require_authoritative_config(app) {
        return;
    }
    let name = params.name.clone();
    match app.client.revoke_project_mcp_server_approval(params).await {
        Ok(_) => app.notify_success(format!(
            "Revoked project MCP server {name}; it stops until approved again"
        )),
        Err(error) => {
            tracing::warn!("Failed to revoke project MCP server approval: {}", error);
            app.notify_error(format!(
                "Failed to revoke project MCP server {name}: {error}"
            ));
        }
    }
    refresh_project_mcp_servers(app).await;
}

/// #7646: the daemon refuses to forget a live approval.
#[allow(clippy::future_not_send)]
pub async fn forget_project_mcp_server_approval(
    app: &mut App,
    params: ForgetProjectMcpServerParams,
) {
    if !require_authoritative_config(app) {
        return;
    }
    let name = params.name.clone();
    match app.client.forget_project_mcp_server_approval(params).await {
        Ok(result) => app.notify_success(format!(
            "Forgot the revoked approval of project MCP server {name}{}",
            if result.credential_cleared {
                "; its credential was cleared"
            } else {
                ""
            }
        )),
        Err(error) => {
            tracing::warn!("Failed to forget project MCP server approval: {}", error);
            app.notify_error(format!(
                "Failed to forget project MCP server approval {name}: {error}"
            ));
        }
    }
    refresh_project_mcp_servers(app).await;
}

/// #7646: drop the approvals of projects that no longer exist.
#[allow(clippy::future_not_send)]
pub async fn prune_project_mcp_approvals(app: &mut App) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.prune_project_mcp_approvals().await {
        Ok(result) => app.notify_success(format!(
            "Pruned {} project MCP approval(s) of deleted projects ({} credential(s) cleared, {} kept)",
            result.removed, result.credentials_cleared, result.remaining
        )),
        Err(error) => {
            tracing::warn!("Failed to prune project MCP approvals: {}", error);
            app.notify_error(format!("Failed to prune project MCP approvals: {error}"));
        }
    }
    refresh_project_mcp_servers(app).await;
}

/// #7646: replace an unreadable approval book; the daemon keeps the value.
#[allow(clippy::future_not_send)]
pub async fn reset_project_mcp_approvals(app: &mut App) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.reset_project_mcp_approvals().await {
        Ok(result) => app.notify_success(format!(
            "Reset the project MCP approvals; the unreadable value is kept in {}",
            result.preserved_in
        )),
        Err(error) => {
            tracing::warn!("Failed to reset project MCP approvals: {}", error);
            app.notify_error(format!("Failed to reset project MCP approvals: {error}"));
        }
    }
    refresh_project_mcp_servers(app).await;
}

#[allow(clippy::future_not_send)]
pub async fn upsert_mcp_server(app: &mut App, server: rsi_common::mcp::McpServerDefinition) {
    if !require_authoritative_config(app) {
        return;
    }
    if let Err(error) = app.client.upsert_mcp_server(server.clone()).await {
        tracing::warn!("Failed to save MCP server: {}", error);
        app.notify_error(format!("Failed to save MCP server: {error}"));
        return;
    }
    refresh_mcp_servers(app).await;
}

#[allow(clippy::future_not_send)]
pub async fn set_mcp_server_enabled(app: &mut App, id: String, enabled: bool) {
    if !require_authoritative_config(app) {
        return;
    }
    if let Err(error) = app.client.set_mcp_server_enabled(id, enabled).await {
        tracing::warn!("Failed to update MCP server enablement: {}", error);
        app.notify_error(format!("Failed to update MCP server: {error}"));
        return;
    }
    refresh_mcp_servers(app).await;
}

#[allow(clippy::future_not_send)]
pub async fn set_mcp_server_secret(
    app: &mut App,
    id: String,
    secret: crate::types::McpSecretString,
) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.set_mcp_server_secret(id, secret).await {
        Ok(metadata) => {
            replace_credential(app, metadata);
            app.notify_success("MCP credential set");
        }
        Err(error) => {
            tracing::warn!("Failed to set MCP credential: {}", error);
            app.notify_error(format!("Failed to set MCP credential: {error}"));
        }
    }
}

#[allow(clippy::future_not_send)]
pub async fn rotate_mcp_server_secret(
    app: &mut App,
    id: String,
    secret: crate::types::McpSecretString,
) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.rotate_mcp_server_secret(id, secret).await {
        Ok(metadata) => {
            replace_credential(app, metadata);
            app.notify_success("MCP credential rotated");
        }
        Err(error) => {
            tracing::warn!("Failed to rotate MCP credential: {}", error);
            app.notify_error(format!("Failed to rotate MCP credential: {error}"));
        }
    }
}

#[allow(clippy::future_not_send)]
pub async fn clear_mcp_server_secret(app: &mut App, id: String) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.clear_mcp_server_secret(id).await {
        Ok(metadata) => {
            replace_credential(app, metadata);
            app.notify_success("MCP credential cleared");
        }
        Err(error) => {
            tracing::warn!("Failed to clear MCP credential: {}", error);
            app.notify_error(format!("Failed to clear MCP credential: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_server_rows::fixtures::app_with_one_server_and_two_discovered;
    use rsi_common::mcp::McpCredentialState;
    use rsi_common::mcp_project::ProjectMcpRoot;

    fn scan(roots: &[(&str, &[&str])]) -> ListProjectMcpServersResult {
        ListProjectMcpServersResult {
            servers: Vec::new(),
            roots: roots
                .iter()
                .map(|(project, problems)| ProjectMcpRoot {
                    project_id: uuid::Uuid::nil(),
                    project_name: (*project).to_string(),
                    path: Some(format!("/srv/{project}")),
                    declared: 0,
                    problems: problems
                        .iter()
                        .map(|problem| (*problem).to_string())
                        .collect(),
                })
                .collect(),
        }
    }

    fn latest_notification(app: &App) -> Option<String> {
        app.notifications
            .iter()
            .next_back()
            .map(|notification| notification.message.clone())
    }

    #[test]
    fn a_scan_problem_is_named_per_project_and_bounded() {
        assert_eq!(scan_problem_notice(&scan(&[("demo", &[])])), None);
        assert_eq!(
            scan_problem_notice(&scan(&[
                ("demo", &[".mcp.json is not valid JSON"]),
                ("clean", &[]),
            ]))
            .as_deref(),
            Some("Project MCP scan: demo: .mcp.json is not valid JSON")
        );
        let many = scan(&[("a", &["one", "two"]), ("b", &["three", "four", "five"])]);
        assert_eq!(
            scan_problem_notice(&many).as_deref(),
            Some("Project MCP scan: a: one; a: two; b: three; and 2 more")
        );
    }

    #[test]
    fn a_scan_is_kept_and_its_problems_are_announced_when_they_change() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let clean = scan(&[("demo", &[])]);
        store_project_mcp_servers(&mut app, clean.clone());
        assert_eq!(app.cached_project_mcp_servers, Some(clean));
        let quiet = app.notifications.iter().count();

        let broken = scan(&[("demo", &[".mcp.json is not valid JSON"])]);
        store_project_mcp_servers(&mut app, broken.clone());
        assert_eq!(app.cached_project_mcp_servers, Some(broken.clone()));
        assert_eq!(app.notifications.iter().count(), quiet + 1);
        assert_eq!(
            latest_notification(&app).as_deref(),
            Some("Project MCP scan: demo: .mcp.json is not valid JSON")
        );

        // The same problem on the next refresh is not announced again.
        store_project_mcp_servers(&mut app, broken);
        assert_eq!(app.notifications.iter().count(), quiet + 1);
    }

    #[test]
    fn a_credential_change_updates_the_row_that_owns_the_id() {
        let mut app = app_with_one_server_and_two_discovered();
        let metadata = |id: &str, state: McpCredentialState| McpCredentialMetadata {
            id: id.to_string(),
            state,
            fingerprint: None,
            set_at: None,
            rotated_from_fingerprint: None,
            cleared_at: None,
            generation: 9,
        };
        replace_credential(&mut app, metadata("proj-wiki", McpCredentialState::Vault));
        replace_credential(&mut app, metadata("docs", McpCredentialState::Cleared));

        let project = app.cached_project_mcp_servers.as_ref().unwrap();
        assert_eq!(project.servers[1].name, "wiki");
        assert_eq!(
            project.servers[1].credential.state,
            McpCredentialState::Vault
        );
        assert_eq!(project.servers[1].credential.generation, 9);
        assert_eq!(
            project.servers[0].credential.state,
            McpCredentialState::Absent
        );
        let operator = app.cached_mcp_servers.as_ref().unwrap();
        assert_eq!(
            operator.servers[0].credential.state,
            McpCredentialState::Cleared
        );
    }
}
