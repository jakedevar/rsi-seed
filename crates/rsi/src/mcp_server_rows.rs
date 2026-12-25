//! Settings row formatting for operator-configured MCP servers and for the
//! servers project roots declare (#7516).

use crate::app::App;
use crate::overlay::skill_preview::TEXT_PREVIEW_MIN_LINE_CHARS;
use rsi_common::mcp::{McpCredentialState, McpServerSummary};
use rsi_common::mcp_project::{
    ProjectMcpDefinition, ProjectMcpServerSummary, ProjectMcpState, is_printable_ascii,
};

/// Longest single value of a repository file a row draws.
const MAX_SHOWN_VALUE_CHARS: usize = 96;
/// Longest command line the description of a row draws.
const MAX_SHOWN_COMMAND_CHARS: usize = 480;
const SHOWN_FINGERPRINT_CHARS: usize = 12;

fn state_label(state: &McpCredentialState) -> &'static str {
    match state {
        McpCredentialState::Vault => "vault",
        McpCredentialState::Cleared => "cleared",
        McpCredentialState::Absent => "absent",
    }
}

pub(crate) fn format_server(summary: &McpServerSummary) -> String {
    let definition = &summary.definition;
    let launch = match &definition.url {
        Some(url) => vec![
            format!("transport:{}", definition.transport.label()),
            format!("url:{}", shown_address(url)),
        ],
        None => vec![
            format!("command:{}", definition.command),
            format!("args:{}", definition.args.len()),
            format!("secrets:{}", definition.secret_env_names.join(",")),
        ],
    };
    let enabled = format!("enabled:{}", if definition.enabled { "on" } else { "off" });
    (std::iter::once(enabled).chain(launch))
        .chain([
            format!("state:{}", state_label(&summary.credential.state)),
            format!(
                "fp:{}",
                summary.credential.fingerprint.as_deref().unwrap_or("-")
            ),
            format!("generation:{}", summary.credential.generation),
        ])
        .collect::<Vec<_>>()
        .join("  ")
}

/// What the list shows before its first answer: `loading…`, or the daemon's one
/// line once the daemon has refused the read (#1380).
fn awaiting(app: &App) -> String {
    if app.client.method_refused("ListMcpServers") {
        return crate::client::unsupported_feature_line("ListMcpServers");
    }
    "loading…".to_string()
}

pub(crate) fn mcp_server_rows(app: &App) -> Vec<(String, String)> {
    match &app.cached_mcp_servers {
        Some(list) => list
            .servers
            .iter()
            .map(|summary| (summary.definition.id.clone(), format_server(summary)))
            .collect(),
        None => vec![("MCP servers".to_string(), awaiting(app))],
    }
}

/// What the cursor rests on in Settings -> MCP Servers: the operator's own
/// servers first, then what the project roots declare.
pub(crate) enum McpRow<'a> {
    Server(&'a McpServerSummary),
    Project(&'a ProjectMcpServerSummary),
}

fn operator_servers(app: &App) -> &[McpServerSummary] {
    app.cached_mcp_servers
        .as_ref()
        .map(|list| list.servers.as_slice())
        .unwrap_or_default()
}

fn project_servers(app: &App) -> &[ProjectMcpServerSummary] {
    app.cached_project_mcp_servers
        .as_ref()
        .map(|list| list.servers.as_slice())
        .unwrap_or_default()
}

/// Operator servers plus discovered project servers: the rows that exist.
pub(crate) fn mcp_row_count(app: &App) -> usize {
    operator_servers(app).len() + project_servers(app).len()
}

/// Rows the section draws: one placeholder while the list loads or is empty.
pub(crate) fn mcp_display_row_count(app: &App) -> usize {
    mcp_row_count(app).max(1)
}

pub(crate) fn mcp_row_at(app: &App, index: usize) -> Option<McpRow<'_>> {
    let servers = operator_servers(app);
    if let Some(server) = servers.get(index) {
        return Some(McpRow::Server(server));
    }
    project_servers(app)
        .get(index - servers.len())
        .map(McpRow::Project)
}

/// One character of a repository file as every row and view draws it: itself
/// when it is printable ASCII, `?` otherwise. No control, invisible,
/// direction-changing or look-alike character reaches the screen.
fn drawn(character: char) -> char {
    if (' '..='~').contains(&character) {
        return character;
    }
    '?'
}

/// `text` cut to `max_chars`, ending in `…` when anything was cut. The text is
/// taken as it is, so text that is already drawn keeps an earlier `…`.
fn cut(text: &str, max_chars: usize) -> String {
    let mut cut: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        cut.push('…');
    }
    cut
}

/// A summary of text out of a repository file: drawn safely, then cut when
/// long. A summary is never what an approval is confirmed from; that is
/// [`project_definition_view`].
fn shown(text: &str, max_chars: usize) -> String {
    let safe: String = text.chars().map(drawn).collect();
    cut(&safe, max_chars)
}

/// The operator's own project name, cut when long.
fn shown_project(name: &str) -> String {
    let printable: String = name
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    cut(&printable, MAX_SHOWN_VALUE_CHARS)
}

fn shown_argument(argument: &str) -> String {
    let text = shown(argument, MAX_SHOWN_VALUE_CHARS);
    if text.is_empty() || text.contains(' ') {
        return format!("\"{text}\"");
    }
    text
}

/// An address without its user-info, query and fragment, which may carry a
/// credential; drawn safely and not cut.
fn address_without_credentials(url: &str) -> String {
    let address = url.split(['?', '#']).next().unwrap_or_default();
    let (scheme, rest) = match address.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), address),
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}{host}/{path}")
        .chars()
        .map(drawn)
        .collect()
}

/// [`address_without_credentials`], cut for a row or a summary.
fn shown_address(url: &str) -> String {
    cut(&address_without_credentials(url), MAX_SHOWN_VALUE_CHARS)
}

fn shown_fingerprint(fingerprint: &str) -> &str {
    fingerprint
        .get(..SHOWN_FINGERPRINT_CHARS)
        .unwrap_or(fingerprint)
}

pub(crate) fn project_state_label(state: ProjectMcpState) -> &'static str {
    match state {
        ProjectMcpState::Pending => "pending",
        ProjectMcpState::Changed => "changed",
        ProjectMcpState::Approved => "approved",
        ProjectMcpState::Unsupported => "unsupported",
    }
}

/// The row label: the server name first, so it survives a narrow column.
pub(crate) fn project_server_label(summary: &ProjectMcpServerSummary) -> String {
    format!(
        "{} ({})",
        summary.name,
        shown_project(&summary.project_name)
    )
}

pub(crate) fn format_project_server(summary: &ProjectMcpServerSummary) -> String {
    let definition = match &summary.definition {
        ProjectMcpDefinition::Stdio {
            command,
            args,
            env_names,
            ..
        } => format!(
            "command:{}  args:{}  vars:{}",
            shown(command, MAX_SHOWN_VALUE_CHARS),
            args.len(),
            shown(&env_names.join(","), MAX_SHOWN_VALUE_CHARS)
        ),
        ProjectMcpDefinition::Remote { url, header_names } => format!(
            "url:{}  headers:{}",
            shown_address(url),
            shown(&header_names.join(","), MAX_SHOWN_VALUE_CHARS)
        ),
    };
    [
        format!("discovered:{}", project_state_label(summary.state)),
        format!("source:{}", summary.source.file()),
        definition,
        format!("state:{}", state_label(&summary.credential.state)),
        format!("fp:{}", shown_fingerprint(&summary.fingerprint)),
    ]
    .join("  ")
}

/// A definition in words, for the row's info text. Long values are cut here;
/// the complete definition is [`project_definition_view`].
fn describe_project_definition(definition: &ProjectMcpDefinition) -> String {
    let (command, args, env_names, cwd) = match definition {
        ProjectMcpDefinition::Remote { url, header_names } => {
            return format!(
                "connects to {} with the headers [{}]",
                shown_address(url),
                shown(&header_names.join(", "), MAX_SHOWN_VALUE_CHARS)
            );
        }
        ProjectMcpDefinition::Stdio {
            command,
            args,
            env_names,
            cwd,
        } => (command, args, env_names, cwd),
    };
    let command_line = std::iter::once(command)
        .chain(args)
        .map(|part| shown_argument(part))
        .collect::<Vec<_>>()
        .join(" ");
    // Each part is already drawn; only the whole line is cut here.
    let mut parts = vec![format!(
        "runs {}",
        cut(&command_line, MAX_SHOWN_COMMAND_CHARS)
    )];
    if !env_names.is_empty() {
        parts.push(format!(
            "with the variables [{}]",
            shown(&env_names.join(", "), MAX_SHOWN_VALUE_CHARS)
        ));
    }
    if let Some(cwd) = cwd {
        parts.push(format!("in {}", shown(cwd, MAX_SHOWN_VALUE_CHARS)));
    }
    parts.join(" ")
}

/// The info text of a discovered row: a summary of the definition and what
/// the operator can do with it.
pub(crate) fn project_server_description(summary: &ProjectMcpServerSummary) -> String {
    let next = match summary.state {
        ProjectMcpState::Pending => {
            "Not started. Press t to read the complete definition, then t again to approve exactly it for this project."
                .to_string()
        }
        ProjectMcpState::Changed => {
            "The definition this project had approved was edited, so the server is stopped. Press t to read the new definition, then t again to approve it."
                .to_string()
        }
        ProjectMcpState::Approved => {
            "Approved: sessions of this project start it. t revokes the approval; s sets the credential its variables receive, r rotates it, d clears it. Enter shows the complete definition."
                .to_string()
        }
        ProjectMcpState::Unsupported => format!(
            "This version cannot start it, so it cannot be approved: {}. Enter shows the complete definition.",
            summary
                .unsupported_reason
                .as_deref()
                .unwrap_or("unsupported definition")
        ),
    };
    format!(
        "Project {} declares {} in {}: it {}. Fingerprint {}. {next}",
        shown_project(&summary.project_name),
        summary.name,
        summary.source.file(),
        describe_project_definition(&summary.definition),
        shown_fingerprint(&summary.fingerprint),
    )
}

const VIEW_INDENT: &str = "    ";

pub(crate) fn tool_catalog_view(
    proposal: &rsi_common::mcp::McpToolCatalogProposal,
) -> Result<String, serde_json::Error> {
    use std::fmt::Write;

    let catalog = serde_json::to_string_pretty(&proposal.tools)?;
    let mut ascii = String::new();
    for character in catalog.chars() {
        if character == '\n' || (' '..='~').contains(&character) {
            ascii.push(character);
        } else {
            for code in character.encode_utf16(&mut [0; 2]) {
                let _ = write!(ascii, "\\u{code:04x}");
            }
        }
    }
    let mut lines = vec![
        "Read all tool definitions before confirming.".to_owned(),
        "Close the preview and press v again to approve.".to_owned(),
        String::new(),
    ];
    for line in ascii.lines() {
        lines.extend(
            line.as_bytes()
                .chunks(TEXT_PREVIEW_MIN_LINE_CHARS)
                .map(|chunk| chunk.iter().copied().map(char::from).collect::<String>()),
        );
    }
    Ok(lines.join("\n"))
}

/// `value` between quotes on indented lines the text view draws whole at any
/// size, so no character is cut and a leading or trailing space shows.
fn push_value(lines: &mut Vec<String>, value: &str) {
    let quoted: Vec<char> = std::iter::once('"')
        .chain(value.chars().map(drawn))
        .chain(std::iter::once('"'))
        .collect();
    for chunk in quoted.chunks(TEXT_PREVIEW_MIN_LINE_CHARS - VIEW_INDENT.len()) {
        lines.push(format!("{VIEW_INDENT}{}", chunk.iter().collect::<String>()));
    }
}

fn push_field(lines: &mut Vec<String>, label: &str, value: &str) {
    lines.push(label.to_string());
    push_value(lines, value);
}

/// Prose on lines the text view draws whole.
fn push_prose(lines: &mut Vec<String>, text: &str) {
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.len() + 1 + word.len() > TEXT_PREVIEW_MIN_LINE_CHARS {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
}

fn push_definition(lines: &mut Vec<String>, definition: &ProjectMcpDefinition) {
    let (command, args, env_names, cwd) = match definition {
        ProjectMcpDefinition::Remote { url, header_names } => {
            push_field(
                lines,
                "Address (user-info and query not shown)",
                &address_without_credentials(url),
            );
            lines.push(format!("Headers, names only: {}", header_names.len()));
            header_names.iter().for_each(|name| push_value(lines, name));
            return;
        }
        ProjectMcpDefinition::Stdio {
            command,
            args,
            env_names,
            cwd,
        } => (command, args, env_names, cwd),
    };
    push_field(lines, "Command", command);
    for (index, argument) in args.iter().enumerate() {
        let label = format!("Argument {} of {}", index + 1, args.len());
        push_field(lines, &label, argument);
    }
    lines.push(format!("Variables, names only: {}", env_names.len()));
    env_names.iter().for_each(|name| push_value(lines, name));
    match cwd {
        Some(cwd) => push_field(lines, "Working directory", cwd),
        None => lines.push("Working directory: not declared (starts in /)".to_string()),
    }
}

/// Whether [`project_definition_view`] shows every character of the
/// definition as it is: all of it is printable ASCII. The daemon lists any
/// other definition as unsupported; this is the interface's own check.
pub(crate) fn definition_is_shown_exactly(definition: &ProjectMcpDefinition) -> bool {
    let ProjectMcpDefinition::Stdio {
        command,
        args,
        env_names,
        cwd,
    } = definition
    else {
        return false;
    };
    std::iter::once(command)
        .chain(args)
        .chain(env_names)
        .chain(cwd)
        .all(|text| is_printable_ascii(text))
}

pub(crate) fn project_definition_title(summary: &ProjectMcpServerSummary) -> String {
    format!("MCP server {}", project_server_label(summary))
}

/// The complete definition of a discovered server: one value per block, each
/// between quotes, on lines the text view draws whole and scrolls through.
/// This is what an approval binds, and the operator is shown it before an
/// approval can be confirmed.
pub(crate) fn project_definition_view(summary: &ProjectMcpServerSummary) -> String {
    let mut lines = Vec::new();
    push_field(&mut lines, "Project", &summary.project_name);
    push_field(&mut lines, "Server", &summary.name);
    push_field(&mut lines, "Declared in", summary.source.file());
    push_field(&mut lines, "State", project_state_label(summary.state));
    push_field(&mut lines, "Fingerprint", &summary.fingerprint);
    lines.push(String::new());
    push_definition(&mut lines, &summary.definition);
    lines.push(String::new());
    let next = match summary.state {
        ProjectMcpState::Pending | ProjectMcpState::Changed => {
            "An approval binds this project to exactly this definition. Scroll to its end, close this view with q, then press t again on the row to approve it.".to_string()
        }
        ProjectMcpState::Approved => {
            "Approved for this project. t on the row revokes the approval.".to_string()
        }
        ProjectMcpState::Unsupported => format!(
            "This version cannot start this server, so it cannot be approved: {}.",
            summary
                .unsupported_reason
                .as_deref()
                .unwrap_or("unsupported definition")
        ),
    };
    push_prose(&mut lines, &next);
    lines.join("\n")
}

/// Rows the MCP Servers tests of this crate share.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use chrono::TimeZone;
    use rsi_common::mcp_project::{ListProjectMcpServersResult, ProjectMcpSource};

    /// One operator server `docs`, then a pending `search` and an approved
    /// `wiki` that the project `demo` declares.
    pub(crate) fn app_with_one_server_and_two_discovered() -> App {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.cached_mcp_servers = Some(rsi_common::mcp::ListMcpServersResult {
            servers: vec![operator_server("docs")],
        });
        app.cached_project_mcp_servers = Some(ListProjectMcpServersResult {
            servers: vec![
                project_server(
                    "search",
                    ProjectMcpState::Pending,
                    stdio("/usr/bin/search", &["serve"], &["SEARCH_TOKEN"]),
                ),
                project_server(
                    "wiki",
                    ProjectMcpState::Approved,
                    stdio("/usr/bin/wiki", &[], &[]),
                ),
            ],
            roots: Vec::new(),
        });
        app
    }

    pub(crate) fn operator_server(id: &str) -> rsi_common::mcp::McpServerSummary {
        rsi_common::mcp::McpServerSummary {
            definition: rsi_common::mcp::McpServerDefinition {
                id: id.to_string(),
                command: "/usr/bin/mcp".to_string(),
                args: vec!["serve".to_string(), "--verbose".to_string()],
                secret_env_names: vec!["MCP_DOCS_TOKEN".to_string()],
                working_dir: None,
                enabled: false,
                ..Default::default()
            },
            credential: rsi_common::mcp::McpCredentialMetadata {
                id: id.to_string(),
                state: rsi_common::mcp::McpCredentialState::Vault,
                fingerprint: Some("abc123".to_string()),
                set_at: Some(chrono::Utc.timestamp_opt(0, 0).unwrap()),
                rotated_from_fingerprint: None,
                cleared_at: None,
                generation: 7,
            },
        }
    }

    pub(crate) fn project_server(
        name: &str,
        state: ProjectMcpState,
        definition: ProjectMcpDefinition,
    ) -> ProjectMcpServerSummary {
        let fingerprint = definition.fingerprint();
        ProjectMcpServerSummary {
            project_id: uuid::Uuid::from_u128(7),
            project_name: "demo".to_string(),
            name: name.to_string(),
            source: ProjectMcpSource::McpJson,
            definition,
            fingerprint,
            state,
            unsupported_reason: (state == ProjectMcpState::Unsupported)
                .then(|| "mcp command must be an absolute path".to_string()),
            approved_at: None,
            credential: rsi_common::mcp::McpCredentialMetadata {
                id: format!("proj-{name}"),
                state: rsi_common::mcp::McpCredentialState::Absent,
                fingerprint: None,
                set_at: None,
                rotated_from_fingerprint: None,
                cleared_at: None,
                generation: 0,
            },
        }
    }

    pub(crate) fn stdio(command: &str, args: &[&str], env_names: &[&str]) -> ProjectMcpDefinition {
        ProjectMcpDefinition::Stdio {
            command: command.to_string(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            env_names: env_names.iter().map(|name| (*name).to_string()).collect(),
            cwd: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::app::app_test_helpers::with_session_list;

    #[test]
    fn mcp_row_renders_metadata_without_secret_bytes() {
        let mut app = with_session_list(0);
        app.cached_mcp_servers = Some(rsi_common::mcp::ListMcpServersResult {
            servers: vec![operator_server("docs")],
        });

        let rows = mcp_server_rows(&app);
        assert_eq!(rows[0].0, "docs");
        assert!(rows[0].1.contains("enabled:off"));
        assert!(rows[0].1.contains("command:/usr/bin/mcp"));
        assert!(rows[0].1.contains("args:2"));
        assert!(rows[0].1.contains("secrets:MCP_DOCS_TOKEN"));
        assert!(rows[0].1.contains("state:vault"));
        assert!(rows[0].1.contains("fp:abc123"));
        assert!(rows[0].1.contains("generation:7"));
    }

    #[test]
    fn a_streamable_http_row_shows_its_transport_and_address_1383() {
        let mut summary = operator_server("pages");
        summary.definition = rsi_common::mcp::McpServerDefinition {
            id: "pages".to_string(),
            enabled: true,
            transport: rsi_common::mcp::McpTransport::StreamableHttp,
            url: Some("https://mcp.example/mcp".to_string()),
            ..Default::default()
        };
        let row = format_server(&summary);
        assert!(
            row.starts_with(
                "enabled:on  transport:streamable_http  url:https://mcp.example/mcp  state:vault"
            ),
            "{row}"
        );
    }

    #[test]
    fn discovered_project_servers_follow_the_operator_servers() {
        let app = with_session_list(0);
        assert_eq!(mcp_row_count(&app), 0);
        assert_eq!(mcp_display_row_count(&app), 1);
        assert!(mcp_row_at(&app, 0).is_none());

        let mut app = app_with_one_server_and_two_discovered();
        assert_eq!(mcp_row_count(&app), 3);
        assert_eq!(mcp_display_row_count(&app), 3);
        assert!(matches!(
            mcp_row_at(&app, 0),
            Some(McpRow::Server(server)) if server.definition.id == "docs"
        ));
        assert!(matches!(
            mcp_row_at(&app, 1),
            Some(McpRow::Project(server)) if server.name == "search"
        ));
        assert!(matches!(
            mcp_row_at(&app, 2),
            Some(McpRow::Project(server)) if server.name == "wiki"
        ));
        assert!(mcp_row_at(&app, 3).is_none());

        // Discovered rows exist before the operator has any server of their own.
        app.cached_mcp_servers = Some(rsi_common::mcp::ListMcpServersResult {
            servers: Vec::new(),
        });
        assert!(matches!(
            mcp_row_at(&app, 0),
            Some(McpRow::Project(server)) if server.name == "search"
        ));
    }

    #[test]
    fn a_discovered_row_shows_its_state_and_the_exact_definition() {
        let pending = project_server(
            "search",
            ProjectMcpState::Pending,
            stdio(
                "/usr/bin/search",
                &["serve", "two words", ""],
                &["SEARCH_TOKEN", "SEARCH_ORG"],
            ),
        );
        assert_eq!(project_server_label(&pending), "search (demo)");
        let value = format_project_server(&pending);
        assert!(
            value.starts_with("discovered:pending  source:.mcp.json  "),
            "{value}"
        );
        assert!(value.contains("command:/usr/bin/search  args:3  vars:SEARCH_TOKEN,SEARCH_ORG"));
        assert!(value.contains("state:absent"));
        assert!(
            value.ends_with(&format!("fp:{}", &pending.fingerprint[..12])),
            "{value}"
        );
        let description = project_server_description(&pending);
        assert!(
            description.starts_with(
                "Project demo declares search in .mcp.json: it runs /usr/bin/search serve \"two words\" \"\" with the variables [SEARCH_TOKEN, SEARCH_ORG]. Fingerprint "
            ),
            "{description}"
        );
        assert!(description.ends_with("then t again to approve exactly it for this project."));

        let approved = project_server(
            "wiki",
            ProjectMcpState::Approved,
            ProjectMcpDefinition::Stdio {
                command: "/usr/bin/wiki".to_string(),
                args: Vec::new(),
                env_names: Vec::new(),
                cwd: Some("/srv/wiki".to_string()),
            },
        );
        assert!(format_project_server(&approved).starts_with("discovered:approved  "));
        let description = project_server_description(&approved);
        assert!(
            description.contains("it runs /usr/bin/wiki in /srv/wiki. "),
            "{description}"
        );
        assert!(description.contains("t revokes the approval"));

        let changed = project_server(
            "wiki",
            ProjectMcpState::Changed,
            stdio("/usr/bin/w2", &[], &[]),
        );
        assert!(format_project_server(&changed).starts_with("discovered:changed  "));
        assert!(
            project_server_description(&changed).contains("was edited, so the server is stopped")
        );

        let unsupported = project_server(
            "bare",
            ProjectMcpState::Unsupported,
            stdio("npx", &["-y"], &[]),
        );
        assert!(format_project_server(&unsupported).starts_with("discovered:unsupported  "));
        assert!(
            project_server_description(&unsupported)
                .contains("it cannot be approved: mcp command must be an absolute path.")
        );
    }

    #[test]
    fn repository_text_is_drawn_without_control_characters_or_address_credentials() {
        let noisy = project_server(
            "noisy",
            ProjectMcpState::Pending,
            stdio(
                "/usr/bin/tool\u{1b}[31m",
                &["line one\nline two", &"x".repeat(300)],
                &[],
            ),
        );
        for text in [
            format_project_server(&noisy),
            project_server_description(&noisy),
        ] {
            assert!(
                text.chars().all(|character| !character.is_control()),
                "{text:?}"
            );
        }
        assert!(project_server_description(&noisy).contains("\"line one?line two\""));
        assert!(project_server_description(&noisy).contains(&format!("{}…", "x".repeat(96))));

        let hosted = project_server(
            "hosted",
            ProjectMcpState::Unsupported,
            ProjectMcpDefinition::Remote {
                url: "https://user:address-password@mcp.example/v1/sse?key=address-key#frag"
                    .to_string(),
                header_names: vec!["authorization".to_string(), "x-org".to_string()],
            },
        );
        let value = format_project_server(&hosted);
        assert!(
            value.contains("url:https://mcp.example/v1/sse  headers:authorization,x-org"),
            "{value}"
        );
        let description = project_server_description(&hosted);
        assert!(
            description.contains(
                "it connects to https://mcp.example/v1/sse with the headers [authorization, x-org]"
            ),
            "{description}"
        );
        for text in [value, description] {
            assert!(!text.contains("address-password"), "{text}");
            assert!(!text.contains("address-key"), "{text}");
        }
    }
}

#[cfg(test)]
mod view_tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn tool_catalog_view_preserves_fields_and_escapes_terminal_controls_8021() {
        use rsi_common::mcp::{McpToolCatalogProposal, McpToolDefinition};

        let description = format!("{}\u{202e}\x1b tail", "x".repeat(100));
        let proposal = McpToolCatalogProposal {
            id: uuid::Uuid::new_v4(),
            tools: vec![McpToolDefinition {
                name: "read".into(),
                description: Some(description),
                input_schema: Some(serde_json::json!({"type": "object"})),
                read_only: true,
            }],
        };
        let view = tool_catalog_view(&proposal).unwrap();
        assert!(
            view.lines()
                .all(|line| line.is_ascii() && line.len() <= TEXT_PREVIEW_MIN_LINE_CHARS)
        );
        let json = view.lines().skip(3).collect::<String>();
        let tools: Vec<McpToolDefinition> = serde_json::from_str(&json).unwrap();
        assert_eq!(tools, proposal.tools);
    }

    /// The value blocks of a view: each label with its lines joined and its
    /// quotes removed, in order.
    fn blocks(view: &str) -> Vec<(String, String)> {
        let mut blocks: Vec<(String, String)> = Vec::new();
        for line in view.lines() {
            match (line.strip_prefix(VIEW_INDENT), blocks.last_mut()) {
                (Some(chunk), Some((_, value))) => value.push_str(chunk),
                _ => blocks.push((line.to_string(), String::new())),
            }
        }
        blocks
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(label, value)| (label, value[1..value.len() - 1].to_string()))
            .collect()
    }

    /// What an approval binds is shown whole: every value in full, however
    /// long, on lines the view never cuts.
    #[test]
    fn the_definition_view_shows_every_character_of_every_value() {
        let long = "x".repeat(700) + " tail";
        let server = project_server(
            "search",
            ProjectMcpState::Pending,
            ProjectMcpDefinition::Stdio {
                command: "/usr/bin/search".to_string(),
                args: vec![
                    "serve".to_string(),
                    long.clone(),
                    " padded ".to_string(),
                    String::new(),
                ],
                env_names: vec!["SEARCH_ORG".to_string(), "SEARCH_TOKEN".to_string()],
                cwd: Some("/srv/search".to_string()),
            },
        );
        assert!(definition_is_shown_exactly(&server.definition));
        let view = project_definition_view(&server);
        assert!(
            view.lines()
                .all(|line| line.chars().count() <= TEXT_PREVIEW_MIN_LINE_CHARS),
            "{view}"
        );
        let text = |value: &str| value.to_string();
        assert_eq!(
            blocks(&view),
            vec![
                (text("Project"), text("demo")),
                (text("Server"), text("search")),
                (text("Declared in"), text(".mcp.json")),
                (text("State"), text("pending")),
                (text("Fingerprint"), server.fingerprint.clone()),
                (text("Command"), text("/usr/bin/search")),
                (text("Argument 1 of 4"), text("serve")),
                (text("Argument 2 of 4"), long),
                (text("Argument 3 of 4"), text(" padded ")),
                (text("Argument 4 of 4"), text("")),
                (
                    text("Variables, names only: 2"),
                    text("SEARCH_ORG\"\"SEARCH_TOKEN")
                ),
                (text("Working directory"), text("/srv/search")),
            ]
        );
        let prose = view.replace('\n', " ");
        assert!(
            prose.contains("press t again on the row to approve it."),
            "{view}"
        );
        assert_eq!(
            project_definition_title(&server),
            "MCP server search (demo)"
        );
    }

    #[test]
    fn the_definition_view_names_what_it_cannot_show_exactly() {
        let hidden = project_server(
            "hidden",
            ProjectMcpState::Unsupported,
            stdio(
                "/usr/bin/tool",
                &["safe\u{202e}txt.exe", "a\u{200b}b\nc"],
                &[],
            ),
        );
        assert!(!definition_is_shown_exactly(&hidden.definition));
        let view = project_definition_view(&hidden);
        assert!(
            view.chars()
                .all(|character| character == '\n' || (' '..='~').contains(&character))
        );
        assert!(view.contains("\"safe?txt.exe\""), "{view}");
        assert!(view.contains("\"a?b?c\""), "{view}");
        assert!(
            view.contains("Working directory: not declared (starts in /)"),
            "{view}"
        );
        let prose = view.replace('\n', " ");
        assert!(
            prose.contains("cannot be approved: mcp command must be an absolute path."),
            "{view}"
        );

        let hosted = project_server(
            "hosted",
            ProjectMcpState::Unsupported,
            ProjectMcpDefinition::Remote {
                url: "https://user:address-password@mcp.example/v1?key=address-key".to_string(),
                header_names: vec!["authorization".to_string()],
            },
        );
        assert!(!definition_is_shown_exactly(&hosted.definition));
        let view = project_definition_view(&hosted);
        assert!(view.contains("\"https://mcp.example/v1\""), "{view}");
        assert!(view.contains("\"authorization\""), "{view}");
        assert!(!view.contains("address-password"), "{view}");
        assert!(!view.contains("address-key"), "{view}");
    }

    fn app_listing(socket: &str, listed: &[&str]) -> (crate::app::App, std::path::PathBuf) {
        let socket = std::path::PathBuf::from(socket);
        crate::served_methods::record_served_methods(
            &socket,
            Some(listed.iter().map(|method| method.to_string()).collect()),
        );
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.client = crate::client::DaemonClient::new(socket.clone());
        app.cached_mcp_servers = None;
        (app, socket)
    }

    #[test]
    fn a_refused_list_shows_the_one_line_not_loading() {
        let (app, socket) = app_listing(
            "/nonexistent/hiding-rule/z1-mcp-missing.sock",
            &["ListSessions"],
        );
        let rows = mcp_server_rows(&app);
        crate::served_methods::forget_served_methods(&socket);
        assert_eq!(
            rows,
            vec![(
                "MCP servers".to_string(),
                "This daemon does not support list mcp servers.".to_string()
            )]
        );
    }

    #[test]
    fn a_list_the_daemon_serves_shows_loading_until_it_answers() {
        let (app, socket) = app_listing(
            "/nonexistent/hiding-rule/z1-mcp-listed.sock",
            &["ListMcpServers"],
        );
        let rows = mcp_server_rows(&app);
        crate::served_methods::forget_served_methods(&socket);
        assert_eq!(
            rows,
            vec![("MCP servers".to_string(), "loading…".to_string())]
        );
    }
}
