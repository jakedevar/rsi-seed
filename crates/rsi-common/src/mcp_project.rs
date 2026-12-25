//! Project-declared MCP servers: discovery and approval wire types (#7516).
//!
//! A repository may declare MCP servers in `.mcp.json` or `.codex/config.toml`.
//! The daemon reads those files as candidates only. A candidate starts for a
//! Harness session only after the operator approved that exact definition for
//! that project: the approval stores a fingerprint of the command, its
//! arguments, its working directory and the names of its variables (or, for a
//! remote server, the address and the header names). Values of variables and
//! headers are never read into these types.

use crate::mcp::{
    McpCredentialMetadata, McpServerDefinition, McpTransport, validate_mcp_server_definition,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const MCP_JSON_FILE: &str = ".mcp.json";
pub const CODEX_CONFIG_FILE: &str = ".codex/config.toml";
/// Largest declaration file the daemon reads.
pub const MAX_PROJECT_MCP_FILE_BYTES: u64 = 256 * 1024;
/// Most servers one declaration file may contribute.
pub const MAX_PROJECT_MCP_SERVERS_PER_FILE: usize = 32;
pub const MAX_PROJECT_MCP_NAME_BYTES: usize = 64;
pub const MAX_PROJECT_MCP_URL_BYTES: usize = 2048;
/// Most approvals the daemon keeps across all projects.
pub const MAX_PROJECT_MCP_APPROVALS: usize = 256;
const FINGERPRINT_HEX_CHARS: usize = 64;

pub const METHOD_LIST: &str = "ListProjectMcpServers";
pub const METHOD_APPROVE: &str = "ApproveProjectMcpServer";
pub const METHOD_REVOKE: &str = "RevokeProjectMcpServerApproval";
pub const METHOD_FORGET: &str = "ForgetProjectMcpServerApproval";
pub const METHOD_PRUNE: &str = "PruneProjectMcpApprovals";
pub const METHOD_RESET: &str = "ResetProjectMcpApprovals";
pub const OPERATOR_METHODS: [&str; 6] = [
    METHOD_LIST,
    METHOD_APPROVE,
    METHOD_REVOKE,
    METHOD_FORGET,
    METHOD_PRUNE,
    METHOD_RESET,
];

/// Refusal: the project no longer declares the server with the fingerprint the
/// operator was shown.
pub const REFUSAL_DEFINITION_CHANGED: &str = "mcp_project_definition_changed";
/// Refusal: this version cannot start the candidate, so it cannot be approved.
pub const REFUSAL_UNSUPPORTED: &str = "mcp_project_candidate_unsupported";
/// Refusal: the operator withdrew the approval while the session was running.
pub const REFUSAL_APPROVAL_REVOKED: &str = "mcp_project_approval_revoked";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectMcpSource {
    McpJson,
    CodexConfig,
}

impl ProjectMcpSource {
    pub const ALL: [Self; 2] = [Self::McpJson, Self::CodexConfig];

    /// The declaration file, relative to the project root.
    #[must_use]
    pub const fn file(self) -> &'static str {
        match self {
            Self::McpJson => MCP_JSON_FILE,
            Self::CodexConfig => CODEX_CONFIG_FILE,
        }
    }
}

/// What a repository declared for one server, without any variable or header
/// value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectMcpDefinition {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        /// Names of the variables the server expects. Names, never values.
        #[serde(default)]
        env_names: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    Remote {
        url: String,
        /// Names of the headers the server expects. Names, never values.
        #[serde(default)]
        header_names: Vec<String>,
    },
}

fn sorted_unique(names: &[String], lowercase: bool) -> Vec<String> {
    let mut names: Vec<String> = names
        .iter()
        .map(|name| {
            if lowercase {
                name.to_ascii_lowercase()
            } else {
                name.clone()
            }
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

impl ProjectMcpDefinition {
    /// The exact-definition fingerprint an approval binds: lowercase hex
    /// SHA-256 of a canonical JSON encoding. Variable names are compared as a
    /// set; header names as a case-insensitive set. Argument order matters.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let canonical = match self {
            Self::Stdio {
                command,
                args,
                env_names,
                cwd,
            } => serde_json::json!([
                "rsi-mcp-project-v1",
                "stdio",
                command,
                args,
                sorted_unique(env_names, false),
                cwd,
            ]),
            Self::Remote { url, header_names } => serde_json::json!([
                "rsi-mcp-project-v1",
                "remote",
                url,
                sorted_unique(header_names, true),
            ]),
        };
        Sha256::digest(canonical.to_string().as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Why this version cannot start the definition, or `None` when it can.
    /// A candidate with a reason is listed and cannot be approved.
    #[must_use]
    pub fn unsupported_reason(&self) -> Option<&'static str> {
        self.launch_definition("project").err()
    }

    /// The definition the Harness MCP launcher runs for an approved candidate,
    /// under the same bounds as an operator-configured server: an absolute
    /// command, bounded arguments and variable names outside the denied set.
    /// `id` names the server's tools.
    ///
    /// # Errors
    ///
    /// Returns the static reason the definition cannot be started.
    pub fn launch_definition(&self, id: &str) -> Result<McpServerDefinition, &'static str> {
        let (command, args, env_names, cwd) = match self {
            Self::Stdio {
                command,
                args,
                env_names,
                cwd,
            } => (command, args, env_names, cwd),
            Self::Remote { url, header_names } => return remote_launch(id, url, header_names),
        };
        let expands = |text: &String| text.contains("${");
        if expands(command) || args.iter().any(expands) || cwd.as_ref().is_some_and(expands) {
            return Err("variable expansion in the command, arguments or cwd is not supported");
        }
        // An approval is only as exact as what the operator was shown: text an
        // interface cannot draw character for character is never approvable.
        let shown_exactly = |text: &String| is_printable_ascii(text);
        if !(shown_exactly(command)
            && args.iter().all(shown_exactly)
            && env_names.iter().all(shown_exactly)
            && cwd.as_ref().is_none_or(shown_exactly))
        {
            return Err(
                "the definition holds characters outside printable ASCII, which cannot be shown exactly",
            );
        }
        let definition = McpServerDefinition {
            id: "project".into(),
            command: command.clone(),
            args: args.clone(),
            secret_env_names: sorted_unique(env_names, false),
            working_dir: cwd.clone(),
            enabled: true,
            ..Default::default()
        };
        validate_mcp_server_definition(&definition)?;
        Ok(McpServerDefinition {
            id: id.to_owned(),
            ..definition
        })
    }
}

/// #1383: a declared header needs a credential, which only an operator sign-in can supply.
fn remote_launch(
    id: &str,
    url: &str,
    header_names: &[String],
) -> Result<McpServerDefinition, &'static str> {
    if !header_names.is_empty() {
        return Err(
            "the server expects request headers, which need an operator sign-in that is not supported yet",
        );
    }
    let definition = McpServerDefinition {
        id: "project".into(),
        enabled: true,
        transport: McpTransport::StreamableHttp,
        url: Some(url.to_owned()),
        ..Default::default()
    };
    validate_mcp_server_definition(&definition)?;
    Ok(McpServerDefinition {
        id: id.to_owned(),
        ..definition
    })
}

/// Whether every character of `text` is printable ASCII (space to `~`), so
/// any interface draws it exactly: no control, invisible, direction-changing
/// or look-alike character.
#[must_use]
pub fn is_printable_ascii(text: &str) -> bool {
    text.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

// #7645: a name without `_` keeps `mcp__{server}__{tool}` unambiguous.
#[must_use]
pub fn valid_project_mcp_name(name: &str) -> bool {
    name.len() <= MAX_PROJECT_MCP_NAME_BYTES && crate::mcp::validate_mcp_server_id(name).is_ok()
}

/// A fingerprint as [`ProjectMcpDefinition::fingerprint`] writes it.
#[must_use]
pub fn valid_project_mcp_fingerprint(fingerprint: &str) -> bool {
    fingerprint.len() == FINGERPRINT_HEX_CHARS
        && fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The vault id that holds the credential of one approved definition. It is
/// derived from the project, the name and the fingerprint, so a changed
/// definition never inherits the credential of the one it replaced.
#[must_use]
pub fn project_mcp_credential_id(project_id: Uuid, name: &str, fingerprint: &str) -> String {
    let canonical = serde_json::json!([
        "rsi-mcp-project-credential-v1",
        project_id.as_hyphenated().to_string(),
        name,
        fingerprint,
    ]);
    let digest: String = Sha256::digest(canonical.to_string().as_bytes())
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("proj-{digest}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectMcpState {
    /// Discovered, never approved for this project. Does not start.
    Pending,
    /// The project approved another definition under this name; this one is a
    /// new candidate. Does not start.
    Changed,
    /// The operator approved exactly this definition for this project.
    Approved,
    /// This version cannot start it. Listed only.
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMcpServerSummary {
    pub project_id: Uuid,
    pub project_name: String,
    pub name: String,
    pub source: ProjectMcpSource,
    pub definition: ProjectMcpDefinition,
    pub fingerprint: String,
    pub state: ProjectMcpState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<DateTime<Utc>>,
    /// Metadata of the credential this exact definition would receive. Its
    /// `id` is the one the MCP secret methods take once the server is approved.
    pub credential: McpCredentialMetadata,
}

/// What the scan found at one project root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMcpRoot {
    pub project_id: Uuid,
    pub project_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// How many servers the root declares.
    pub declared: usize,
    /// Files or entries the scan could not use, one static sentence each.
    #[serde(default)]
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListProjectMcpServersParams {
    /// One project; omitted scans every project root.
    #[serde(default)]
    pub project_id: Option<Uuid>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListProjectMcpServersResult {
    pub servers: Vec<ProjectMcpServerSummary>,
    pub roots: Vec<ProjectMcpRoot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveProjectMcpServerParams {
    pub project_id: Uuid,
    pub name: String,
    /// The fingerprint the operator was shown. The approval is refused when
    /// the project no longer declares the server with it.
    pub fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeProjectMcpServerParams {
    pub project_id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeProjectMcpServerResult {
    pub project_id: Uuid,
    pub name: String,
    pub revoked_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgetProjectMcpServerParams {
    pub project_id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgetProjectMcpServerResult {
    pub project_id: Uuid,
    pub name: String,
    pub credential_cleared: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PruneProjectMcpApprovalsParams {}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PruneProjectMcpApprovalsResult {
    pub removed: usize,
    pub credentials_cleared: usize,
    pub remaining: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResetProjectMcpApprovalsParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResetProjectMcpApprovalsResult {
    pub preserved_in: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdio(command: &str, args: &[&str], env_names: &[&str]) -> ProjectMcpDefinition {
        ProjectMcpDefinition::Stdio {
            command: command.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env_names: env_names.iter().map(|name| (*name).to_owned()).collect(),
            cwd: None,
        }
    }

    #[test]
    fn fingerprint_binds_command_arguments_cwd_and_variable_names() {
        let base = stdio("/usr/bin/docs", &["--stdio", "a"], &["DOCS_TOKEN"]);
        let fingerprint = base.fingerprint();
        assert!(valid_project_mcp_fingerprint(&fingerprint));
        assert_eq!(fingerprint, base.clone().fingerprint());

        let changed = [
            stdio("/usr/bin/other", &["--stdio", "a"], &["DOCS_TOKEN"]),
            stdio("/usr/bin/docs", &["a", "--stdio"], &["DOCS_TOKEN"]),
            stdio("/usr/bin/docs", &["--stdio", "a", "b"], &["DOCS_TOKEN"]),
            stdio("/usr/bin/docs", &["--stdio", "a"], &["OTHER_TOKEN"]),
            stdio("/usr/bin/docs", &["--stdio", "a"], &[]),
            // One argument is never confused with two.
            stdio("/usr/bin/docs", &["--stdio\",\"a"], &["DOCS_TOKEN"]),
            ProjectMcpDefinition::Stdio {
                command: "/usr/bin/docs".into(),
                args: vec!["--stdio".into(), "a".into()],
                env_names: vec!["DOCS_TOKEN".into()],
                cwd: Some("/srv".into()),
            },
        ];
        for definition in changed {
            assert_ne!(definition.fingerprint(), fingerprint, "{definition:?}");
        }
    }

    #[test]
    fn fingerprint_ignores_the_order_of_names() {
        assert_eq!(
            stdio("/usr/bin/docs", &[], &["B_TOKEN", "A_TOKEN", "A_TOKEN"]).fingerprint(),
            stdio("/usr/bin/docs", &[], &["A_TOKEN", "B_TOKEN"]).fingerprint()
        );
        let remote = |url: &str, headers: &[&str]| ProjectMcpDefinition::Remote {
            url: url.into(),
            header_names: headers.iter().map(|name| (*name).to_owned()).collect(),
        };
        assert_eq!(
            remote("https://mcp.example/a", &["Authorization", "X-Org"]).fingerprint(),
            remote("https://mcp.example/a", &["x-org", "authorization"]).fingerprint()
        );
        assert_ne!(
            remote("https://mcp.example/a", &["Authorization"]).fingerprint(),
            remote("https://mcp.example/b", &["Authorization"]).fingerprint()
        );
        assert_ne!(
            remote("https://mcp.example/a", &["Authorization"]).fingerprint(),
            remote("https://mcp.example/a", &[]).fingerprint()
        );
    }

    #[test]
    fn launch_definition_keeps_the_operator_server_bounds() {
        let definition = stdio("/usr/bin/docs", &["--stdio"], &["DOCS_TOKEN", "DOCS_TOKEN"])
            .launch_definition("docs-1")
            .unwrap();
        assert_eq!(definition.id, "docs-1");
        assert_eq!(definition.command, "/usr/bin/docs");
        assert_eq!(definition.secret_env_names, vec!["DOCS_TOKEN".to_owned()]);
        assert!(definition.enabled);

        for unsupported in [
            stdio("npx", &["-y", "server"], &[]),
            stdio("/usr/bin/docs", &["${HOME}/data"], &[]),
            stdio("/usr/bin/docs", &[], &["LD_PRELOAD"]),
            stdio("/usr/bin/docs", &[], &["NODE_OPTIONS"]),
            // Text that cannot be drawn character for character: a line break,
            // an escape sequence, a direction override, a zero-width space and
            // a look-alike letter.
            stdio("/usr/bin/docs", &["-c", "line one\nline two"], &[]),
            stdio("/usr/bin/docs", &["\u{1b}[2Khidden"], &[]),
            stdio("/usr/bin/docs", &["safe\u{202e}txt.exe"], &[]),
            stdio("/usr/bin/do\u{200b}cs", &[], &[]),
            stdio("/usr/bin/d\u{43e}cs", &[], &[]),
            ProjectMcpDefinition::Stdio {
                command: "/usr/bin/docs".into(),
                args: Vec::new(),
                env_names: Vec::new(),
                cwd: Some("/srv/d\u{e9}p\u{f4}t".into()),
            },
            ProjectMcpDefinition::Stdio {
                command: "/usr/bin/docs".into(),
                args: Vec::new(),
                env_names: Vec::new(),
                cwd: Some("relative".into()),
            },
        ] {
            assert!(
                unsupported.unsupported_reason().is_some(),
                "{unsupported:?}"
            );
        }
        assert_eq!(stdio("/usr/bin/docs", &[], &[]).unsupported_reason(), None);
    }

    #[test]
    fn a_remote_definition_launches_only_a_public_https_address_without_headers_1383() {
        let remote = |url: &str, headers: &[&str]| ProjectMcpDefinition::Remote {
            url: url.into(),
            header_names: headers.iter().map(|name| (*name).to_owned()).collect(),
        };
        let definition = remote("https://mcp.example/a", &[])
            .launch_definition("Docs_1")
            .unwrap();
        assert_eq!(definition.id, "Docs_1");
        assert_eq!(definition.transport, McpTransport::StreamableHttp);
        assert_eq!(definition.url.as_deref(), Some("https://mcp.example/a"));
        assert_eq!(definition.command, "");
        assert!(definition.enabled);

        assert_eq!(
            remote("https://mcp.example/a", &["authorization"]).unsupported_reason(),
            Some(
                "the server expects request headers, which need an operator sign-in that is not supported yet"
            )
        );
        for url in [
            "http://mcp.example/a",
            "https://user:pass@mcp.example/a",
            "https://mcp.example/a?key=value",
            "https://mcp.example/a#part",
            "https://127.0.0.1/a",
            "https://2130706433/a",
            "https://169.254.169.254/a",
            "https://[::1]/a",
            "https://localhost/a",
            "https://mcp.example/\u{202e}a",
            "ftp://mcp.example/a",
            "mcp.example/a",
            "",
        ] {
            assert!(
                remote(url, &[]).unsupported_reason().is_some(),
                "{url:?} must not be launchable"
            );
        }
    }

    #[test]
    fn names_and_fingerprints_are_bounded_ascii() {
        for name in ["docs", "docs1", "chrome-devtools", &"n".repeat(64)] {
            assert!(valid_project_mcp_name(name), "{name}");
        }
        for name in [
            "",
            "my server",
            "docs/1",
            "d\u{e9}cs",
            &"n".repeat(65),
            "Docs",
            "docs_",
            "a_b",
            "-docs",
            "docs-",
            "a--b",
        ] {
            assert!(!valid_project_mcp_name(name), "{name}");
        }
        assert!(!valid_project_mcp_fingerprint("abc"));
        assert!(!valid_project_mcp_fingerprint(&"A".repeat(64)));
    }

    #[test]
    fn credential_id_is_a_canonical_mcp_id_bound_to_the_exact_definition() {
        let project = Uuid::from_u128(7);
        let fingerprint = stdio("/usr/bin/docs", &[], &["DOCS_TOKEN"]).fingerprint();
        let id = project_mcp_credential_id(project, "docs", &fingerprint);
        assert_eq!(crate::mcp::validate_mcp_server_id(&id), Ok(()));
        assert_eq!(id, project_mcp_credential_id(project, "docs", &fingerprint));
        let other = stdio("/usr/bin/docs", &["--write"], &["DOCS_TOKEN"]).fingerprint();
        for different in [
            project_mcp_credential_id(Uuid::from_u128(8), "docs", &fingerprint),
            project_mcp_credential_id(project, "docs2", &fingerprint),
            project_mcp_credential_id(project, "docs", &other),
        ] {
            assert_ne!(different, id);
        }
    }

    #[test]
    fn definitions_round_trip_without_a_value_field() {
        let definition = stdio("/usr/bin/docs", &["--stdio"], &["DOCS_TOKEN"]);
        let encoded = serde_json::to_value(&definition).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "transport": "stdio",
                "command": "/usr/bin/docs",
                "args": ["--stdio"],
                "env_names": ["DOCS_TOKEN"],
            })
        );
        assert_eq!(
            serde_json::from_value::<ProjectMcpDefinition>(encoded).unwrap(),
            definition
        );
        let with_value = serde_json::json!({
            "transport": "stdio",
            "command": "/usr/bin/docs",
            "env": {"DOCS_TOKEN": "value"},
        });
        assert!(serde_json::from_value::<ProjectMcpDefinition>(with_value).is_err());
    }
}
