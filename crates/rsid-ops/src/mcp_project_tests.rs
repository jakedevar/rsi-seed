use super::*;
use crate::vault::{VaultHandleBuilder, VaultSettings};
use rsi_common::mcp::{METHOD_CLEAR_SECRET, METHOD_SET_SECRET};
use std::fs;
use tempfile::TempDir;

/// Stands for a variable or header value in a declaration file. No scan
/// result, RPC answer or event may ever contain it.
const VALUE_CANARY: &str = "project-mcp-value-canary-7516";

struct World {
    temp: TempDir,
    store: SharedStore,
    vault: VaultHandle,
}

fn world() -> World {
    let temp = TempDir::new().unwrap();
    let store = Arc::new(rsid_core::store_lock::Mutex::new(
        Store::open_in_memory().unwrap(),
    ));
    let vault = VaultHandleBuilder::new(Arc::new(VaultSettings::default()))
        .dir(temp.path().join("vault"))
        .open()
        .unwrap();
    World { temp, store, vault }
}

impl World {
    async fn insert_project(&self, name: &str, path: Option<PathBuf>) -> Uuid {
        let now = Utc::now();
        let project = Project {
            id: Uuid::new_v4(),
            name: name.into(),
            path,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: now,
            updated_at: now,
        };
        self.store.lock().await.insert_project(&project).unwrap();
        project.id
    }

    /// A project whose root is a fresh directory.
    async fn project(&self, name: &str) -> (Uuid, PathBuf) {
        let root = self.temp.path().join(name);
        fs::create_dir_all(&root).unwrap();
        (self.insert_project(name, Some(root.clone())).await, root)
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        handle(&self.store, &self.vault, method, false, &params).await
    }

    async fn list(&self) -> ListProjectMcpServersResult {
        serde_json::from_value(self.call(METHOD_LIST, Value::Null).await.unwrap()).unwrap()
    }

    /// The one listed server of `project` named `name`.
    async fn server(&self, project: Uuid, name: &str) -> ProjectMcpServerSummary {
        let mut matching: Vec<_> = self
            .list()
            .await
            .servers
            .into_iter()
            .filter(|server| server.project_id == project && server.name == name)
            .collect();
        assert_eq!(matching.len(), 1, "{name}");
        matching.remove(0)
    }

    async fn approve(&self, project: Uuid, name: &str, fingerprint: &str) -> Result<Value> {
        self.call(
            METHOD_APPROVE,
            json!({"project_id": project, "name": name, "fingerprint": fingerprint}),
        )
        .await
    }

    /// Approve what the project root declares now; returns its fingerprint.
    async fn approve_declared(&self, project: Uuid, name: &str) -> String {
        let fingerprint = self.server(project, name).await.fingerprint;
        self.approve(project, name, &fingerprint).await.unwrap();
        fingerprint
    }

    async fn plan(&self, project: Uuid, root: &Path) -> LaunchPlan {
        launch_plan(&self.store, Some(project), root).await
    }

    fn set_secret(&self, store: &Store, method: &str, id: &str) -> Result<Value> {
        let params = match method {
            METHOD_CLEAR_SECRET => json!({"id": id}),
            _ => json!({"id": id, "secret": "project-mcp-secret-7516"}),
        };
        crate::mcp_config::handle(store, &self.vault, method, false, &params)
    }
}

fn write_mcp_json(root: &Path, servers: Value) {
    fs::write(
        root.join(".mcp.json"),
        json!({"mcpServers": servers}).to_string(),
    )
    .unwrap();
}

/// `(server, reason)` for every server the plan holds back.
fn held(plan: &LaunchPlan) -> Vec<(String, String)> {
    plan.events
        .iter()
        .filter(|(subtype, _)| *subtype == "mcp_project_servers_pending")
        .flat_map(|(_, data)| data["servers"].as_array().cloned().unwrap_or_default())
        .map(|server| {
            (
                server["server_id"].as_str().unwrap().to_owned(),
                server["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn held_one(name: &str, reason: &str) -> Vec<(String, String)> {
    vec![(name.to_owned(), reason.to_owned())]
}

fn stdio(
    command: &str,
    args: &[&str],
    env_names: &[&str],
    cwd: Option<&str>,
) -> ProjectMcpDefinition {
    ProjectMcpDefinition::Stdio {
        command: command.into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        env_names: env_names.iter().map(|name| (*name).to_owned()).collect(),
        cwd: cwd.map(str::to_owned),
    }
}

fn remote(url: &str) -> ProjectMcpDefinition {
    ProjectMcpDefinition::Remote {
        url: url.into(),
        header_names: vec!["authorization".into()],
    }
}

#[test]
fn scan_reads_both_files_as_candidates_and_never_a_value() {
    let temp = TempDir::new().unwrap();
    write_mcp_json(
        temp.path(),
        json!({
            "docs": {
                "command": "/usr/bin/docs",
                "args": ["--stdio"],
                "env": {"DOCS_TOKEN": VALUE_CANARY, "A_REGION": "eu"},
            },
            "hosted": {
                "type": "http",
                "url": "https://mcp.example/v1",
                "headers": {"Authorization": VALUE_CANARY},
            },
            "off": {"command": "/usr/bin/off", "disabled": true},
        }),
    );
    fs::create_dir_all(temp.path().join(".codex")).unwrap();
    fs::write(
        temp.path().join(".codex/config.toml"),
        format!(
            r#"
model = "unrelated"

[mcp_servers.search]
command = "/usr/bin/search"
args = ["serve"]
env_vars = ["SEARCH_KEY"]
cwd = "/srv/search"

[mcp_servers.search.env]
SEARCH_TOKEN = "{VALUE_CANARY}"

[mcp_servers.docs]
command = "/usr/bin/docs"
args = ["--stdio"]
env = {{ DOCS_TOKEN = "other", A_REGION = "us" }}

[mcp_servers.remote]
url = "https://mcp.example/v2"
bearer_token_env_var = "REMOTE_TOKEN"

[mcp_servers.sleeping]
command = "/usr/bin/sleeping"
enabled = false
"#
        ),
    )
    .unwrap();

    let scan = scan_root(temp.path());
    assert_eq!(scan.problems, Vec::<String>::new());
    let declared: Vec<_> = scan
        .candidates
        .iter()
        .map(|candidate| {
            (
                candidate.name.as_str(),
                candidate.source,
                &candidate.definition,
            )
        })
        .collect();
    // `docs` is declared identically by both files: one candidate.
    assert_eq!(
        declared,
        vec![
            (
                "docs",
                ProjectMcpSource::McpJson,
                &stdio(
                    "/usr/bin/docs",
                    &["--stdio"],
                    &["A_REGION", "DOCS_TOKEN"],
                    None
                ),
            ),
            (
                "hosted",
                ProjectMcpSource::McpJson,
                &remote("https://mcp.example/v1"),
            ),
            (
                "remote",
                ProjectMcpSource::CodexConfig,
                &remote("https://mcp.example/v2"),
            ),
            (
                "search",
                ProjectMcpSource::CodexConfig,
                &stdio(
                    "/usr/bin/search",
                    &["serve"],
                    &["SEARCH_KEY", "SEARCH_TOKEN"],
                    Some("/srv/search"),
                ),
            ),
        ]
    );
    for candidate in &scan.candidates {
        assert_eq!(candidate.fingerprint, candidate.definition.fingerprint());
    }
    assert!(!format!("{scan:?}").contains(VALUE_CANARY));
}

#[test]
fn scan_names_what_it_cannot_use_without_echoing_it() {
    let temp = TempDir::new().unwrap();
    let mcp_json = temp.path().join(".mcp.json");
    let codex = temp.path().join(".codex/config.toml");
    fs::write(&mcp_json, "{not json").unwrap();
    fs::create_dir_all(temp.path().join(".codex")).unwrap();
    fs::write(&codex, "mcp_servers = 3\n").unwrap();
    let scan = scan_root(temp.path());
    assert!(scan.candidates.is_empty());
    assert_eq!(
        scan.problems,
        vec![
            ".mcp.json is not valid JSON".to_owned(),
            ".codex/config.toml does not hold a table of servers".to_owned(),
        ]
    );

    // The unusable entries sort and insert before the servers, so either map
    // order reads them before the per-file limit ends the file.
    fs::remove_file(&codex).unwrap();
    let mut servers = Map::new();
    servers.insert("bad name".into(), json!({"command": "/usr/bin/server"}));
    servers.insert(
        "bad-args".into(),
        json!({"command": "/usr/bin/server", "args": "one"}),
    );
    servers.insert("no-command".into(), json!({"args": ["only"]}));
    for index in 0..MAX_PROJECT_MCP_SERVERS_PER_FILE + 3 {
        servers.insert(
            format!("server-{index:02}"),
            json!({"command": "/usr/bin/server"}),
        );
    }
    write_mcp_json(temp.path(), Value::Object(servers));
    let scan = scan_root(temp.path());
    assert_eq!(scan.candidates.len(), MAX_PROJECT_MCP_SERVERS_PER_FILE);
    assert_eq!(
        scan.problems,
        vec![
            ".mcp.json declares more than 32 servers; the rest are ignored".to_owned(),
            ".mcp.json declares 1 server name(s) that are not 1 to 64 ASCII letters, digits, _ or -"
                .to_owned(),
            ".mcp.json declares 2 server(s) with a definition that cannot be read".to_owned(),
        ]
    );
    assert!(!format!("{scan:?}").contains("bad name"));

    let padding = " ".repeat(MAX_PROJECT_MCP_FILE_BYTES as usize);
    fs::write(&mcp_json, format!("{padding}{{\"mcpServers\":{{}}}}")).unwrap();
    assert_eq!(
        scan_root(temp.path()).problems,
        vec![".mcp.json is larger than 256 KiB".to_owned()]
    );

    fs::remove_file(&mcp_json).unwrap();
    assert_eq!(scan_root(temp.path()), RootScan::default());
}

#[tokio::test]
async fn of_two_projects_declaring_one_name_only_the_approved_definition_starts() {
    let world = world();
    let (first, first_root) = world.project("first").await;
    let (second, second_root) = world.project("second").await;
    write_mcp_json(
        &first_root,
        json!({"docs": {"command": "/usr/bin/docs", "args": ["--read-only"]}}),
    );
    write_mcp_json(
        &second_root,
        json!({"docs": {"command": "/usr/bin/docs", "args": ["--write"]}}),
    );

    // Nothing starts before approval.
    for (project, root) in [(first, &first_root), (second, &second_root)] {
        assert_eq!(
            world.server(project, "docs").await.state,
            ProjectMcpState::Pending
        );
        let plan = world.plan(project, root).await;
        assert!(plan.servers.is_empty());
        assert_eq!(held(&plan), held_one("docs", "unapproved"));
    }

    let first_fingerprint = world.approve_declared(first, "docs").await;

    let plan = world.plan(first, &first_root).await;
    assert_eq!(plan.servers.len(), 1);
    assert_eq!(plan.servers[0].definition.id, "docs");
    assert_eq!(plan.servers[0].definition.command, "/usr/bin/docs");
    assert_eq!(
        plan.servers[0].definition.args,
        vec!["--read-only".to_owned()]
    );
    assert!(plan.events.is_empty());
    let approved = world.server(first, "docs").await;
    assert_eq!(approved.state, ProjectMcpState::Approved);
    assert!(approved.approved_at.is_some());

    // The second project uses the same name for another definition: it stays
    // pending, and the first project's approval cannot be given to it.
    let plan = world.plan(second, &second_root).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("docs", "unapproved"));
    assert_eq!(
        world.server(second, "docs").await.state,
        ProjectMcpState::Pending
    );
    let error = world
        .approve(second, "docs", &first_fingerprint)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains(REFUSAL_DEFINITION_CHANGED),
        "{error}"
    );

    // An approval binds the project, not only the definition: a session of the
    // second project, or of no project, in the first root starts nothing.
    assert!(world.plan(second, &first_root).await.servers.is_empty());
    assert!(
        launch_plan(&world.store, None, &first_root)
            .await
            .servers
            .is_empty()
    );
    assert!(
        launch_plan(&world.store, Some(Project::HOME_ID), &first_root)
            .await
            .servers
            .is_empty()
    );
}

#[tokio::test]
async fn an_edit_after_approval_stops_the_server_until_it_is_approved_again() {
    let world = world();
    let (project, root) = world.project("edited").await;
    let original = json!({
        "command": "/usr/bin/docs",
        "args": ["--read-only"],
        "env": {"DOCS_TOKEN": "first value"},
    });
    write_mcp_json(&root, json!({"docs": original}));
    let approved = world.approve_declared(project, "docs").await;
    let plan = world.plan(project, &root).await;
    assert_eq!(plan.servers.len(), 1);
    let running = plan.servers[0].guard.clone();
    assert_eq!(running.refusal().await, None);

    let edits = [
        json!({"command": "/usr/bin/docs", "args": ["--write"], "env": {"DOCS_TOKEN": "x"}}),
        json!({"command": "/usr/bin/other", "args": ["--read-only"], "env": {"DOCS_TOKEN": "x"}}),
        json!({"command": "/usr/bin/docs", "args": ["--read-only"], "env": {"OTHER_TOKEN": "x"}}),
        json!({"command": "/usr/bin/docs", "args": ["--read-only"]}),
    ];
    for edit in edits {
        write_mcp_json(&root, json!({"docs": edit}));
        let plan = world.plan(project, &root).await;
        assert!(plan.servers.is_empty(), "{edit}");
        assert_eq!(held(&plan), held_one("docs", "changed"), "{edit}");
        // A session that started the server before the edit loses it too.
        assert_eq!(
            running.refusal().await,
            Some(REFUSAL_DEFINITION_CHANGED),
            "{edit}"
        );
        let listed = world.server(project, "docs").await;
        assert_eq!(listed.state, ProjectMcpState::Changed, "{edit}");
        assert_eq!(listed.approved_at, None);
        assert_ne!(listed.fingerprint, approved);
    }

    // Removing the declaration stops it as well.
    write_mcp_json(&root, json!({}));
    assert!(world.plan(project, &root).await.servers.is_empty());
    assert_eq!(running.refusal().await, Some(REFUSAL_DEFINITION_CHANGED));

    // A changed value is not a changed definition: values are the operator's.
    write_mcp_json(
        &root,
        json!({"docs": {
            "command": "/usr/bin/docs",
            "args": ["--read-only"],
            "env": {"DOCS_TOKEN": "second value"},
        }}),
    );
    assert_eq!(world.plan(project, &root).await.servers.len(), 1);
    assert_eq!(running.refusal().await, None);

    // The edited definition is a new candidate with its own approval.
    write_mcp_json(
        &root,
        json!({"docs": {"command": "/usr/bin/docs", "args": ["--write"]}}),
    );
    assert!(world.plan(project, &root).await.servers.is_empty());
    let edited = world.approve_declared(project, "docs").await;
    assert_ne!(edited, approved);
    let plan = world.plan(project, &root).await;
    assert_eq!(plan.servers.len(), 1);
    assert_eq!(plan.servers[0].definition.args, vec!["--write".to_owned()]);
    assert_eq!(plan.servers[0].guard.refusal().await, None);
    assert_eq!(running.refusal().await, Some(REFUSAL_DEFINITION_CHANGED));

    // Putting the first definition back does not bring its approval back.
    write_mcp_json(&root, json!({"docs": original}));
    let plan = world.plan(project, &root).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("docs", "changed"));
    assert_eq!(running.refusal().await, Some(REFUSAL_APPROVAL_REVOKED));
}

#[tokio::test]
async fn the_scan_lists_what_every_project_root_declares_and_writes_nothing() {
    let world = world();
    let (declaring, declaring_root) = world.project("declaring").await;
    world.project("empty").await;
    let (_, broken_root) = world.project("broken").await;
    world.insert_project("pathless", None).await;
    // The home project's root is the operator's home: it is not scanned.
    world
        .store
        .lock()
        .await
        .ensure_home_project(world.temp.path())
        .unwrap();
    write_mcp_json(
        world.temp.path(),
        json!({"home": {"command": "/usr/bin/home"}}),
    );
    write_mcp_json(
        &declaring_root,
        json!({
            "docs": {"command": "/usr/bin/docs", "env": {"DOCS_TOKEN": VALUE_CANARY}},
            "hosted": {"url": "https://mcp.example/v1", "headers": {"X-Key": VALUE_CANARY}},
            "npx-server": {"command": "npx", "args": ["-y", "some-package"]},
        }),
    );
    fs::write(broken_root.join(".mcp.json"), "[").unwrap();
    let before = fs::read(declaring_root.join(".mcp.json")).unwrap();

    let answer = world.call(METHOD_LIST, Value::Null).await.unwrap();
    assert!(!answer.to_string().contains(VALUE_CANARY));
    let result: ListProjectMcpServersResult = serde_json::from_value(answer).unwrap();
    // The test store holds a project of its own, so the roots made here are
    // picked out by name. Every project is a root, in name order.
    let made_here = ["broken", "declaring", "empty", "pathless"];
    let roots: Vec<_> = result
        .roots
        .iter()
        .filter(|root| made_here.contains(&root.project_name.as_str()))
        .map(|root| {
            (
                root.project_name.as_str(),
                root.declared,
                root.problems.len(),
            )
        })
        .collect();
    assert_eq!(
        roots,
        vec![
            ("broken", 0, 1),
            ("declaring", 3, 0),
            ("empty", 0, 0),
            ("pathless", 0, 1),
        ]
    );
    assert!(
        result
            .roots
            .iter()
            .all(|root| root.project_id != Project::HOME_ID),
        "the home project is not a scanned root"
    );
    let declaring_path = declaring_root.to_string_lossy().into_owned();
    let declaring_listed = result
        .roots
        .iter()
        .find(|root| root.project_id == declaring)
        .unwrap();
    assert_eq!(
        declaring_listed.path.as_deref(),
        Some(declaring_path.as_str())
    );
    let servers: Vec<_> = result
        .servers
        .iter()
        .map(|server| (server.name.as_str(), server.state, server.project_id))
        .collect();
    assert_eq!(
        servers,
        vec![
            ("docs", ProjectMcpState::Pending, declaring),
            ("hosted", ProjectMcpState::Unsupported, declaring),
            ("npx-server", ProjectMcpState::Unsupported, declaring),
        ]
    );
    assert_eq!(
        result.servers[0].definition,
        stdio("/usr/bin/docs", &[], &["DOCS_TOKEN"], None)
    );

    // Read-only: the file is untouched and no approval record was created.
    assert_eq!(fs::read(declaring_root.join(".mcp.json")).unwrap(), before);
    assert_eq!(
        world
            .store
            .lock()
            .await
            .get_daemon_setting(APPROVALS_KEY)
            .unwrap(),
        None
    );

    let one: ListProjectMcpServersResult = serde_json::from_value(
        world
            .call(METHOD_LIST, json!({"project_id": declaring}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(one.roots.len(), 1);
    assert_eq!(one.servers.len(), 3);
    for unknown in [Uuid::new_v4(), Project::HOME_ID] {
        let error = world
            .call(METHOD_LIST, json!({"project_id": unknown}))
            .await
            .unwrap_err();
        assert!(matches!(error, DaemonError::InvalidParam(_)), "{error}");
    }
}

#[tokio::test]
async fn a_revoked_approval_stops_the_server_and_can_be_given_again() {
    let world = world();
    let (project, root) = world.project("revoked").await;
    write_mcp_json(&root, json!({"docs": {"command": "/usr/bin/docs"}}));
    world.approve_declared(project, "docs").await;
    let running = world.plan(project, &root).await.servers[0].guard.clone();
    assert_eq!(running.refusal().await, None);

    let revoke = json!({"project_id": project, "name": "docs"});
    let revoked: RevokeProjectMcpServerResult =
        serde_json::from_value(world.call(METHOD_REVOKE, revoke.clone()).await.unwrap()).unwrap();
    assert_eq!(
        (revoked.project_id, revoked.name.as_str()),
        (project, "docs")
    );
    assert_eq!(running.refusal().await, Some(REFUSAL_APPROVAL_REVOKED));
    let plan = world.plan(project, &root).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("docs", "unapproved"));
    assert_eq!(
        world.server(project, "docs").await.state,
        ProjectMcpState::Pending
    );
    // The record is kept with its revocation time; nothing is deleted.
    let stored = world
        .store
        .lock()
        .await
        .get_daemon_setting(APPROVALS_KEY)
        .unwrap()
        .unwrap();
    assert!(stored.contains("\"revoked_at\""), "{stored}");
    let error = world.call(METHOD_REVOKE, revoke).await.unwrap_err();
    assert!(matches!(error, DaemonError::InvalidParam(_)), "{error}");

    world.approve_declared(project, "docs").await;
    assert_eq!(world.plan(project, &root).await.servers.len(), 1);
    assert_eq!(running.refusal().await, None);
}

#[tokio::test]
async fn a_candidate_this_version_cannot_start_is_listed_and_cannot_be_approved() {
    let world = world();
    let (project, root) = world.project("unsupported").await;
    write_mcp_json(
        &root,
        json!({
            "bare": {"command": "npx", "args": ["-y", "some-package"]},
            "expanding": {"command": "/usr/bin/docs", "args": ["${HOME}/data"]},
            "hosted": {"type": "sse", "url": "https://mcp.example/sse"},
            "preload": {"command": "/usr/bin/docs", "env": {"LD_PRELOAD": "x"}},
        }),
    );
    for name in ["bare", "expanding", "hosted", "preload"] {
        let listed = world.server(project, name).await;
        assert_eq!(listed.state, ProjectMcpState::Unsupported, "{name}");
        assert!(listed.unsupported_reason.is_some(), "{name}");
        let error = world
            .approve(project, name, &listed.fingerprint)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(REFUSAL_UNSUPPORTED),
            "{name}: {error}"
        );
    }
    let plan = world.plan(project, &root).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan).len(), 4);
    assert_eq!(
        world
            .store
            .lock()
            .await
            .get_daemon_setting(APPROVALS_KEY)
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn the_project_methods_are_operator_only_and_validate_their_requests() {
    let world = world();
    let (project, root) = world.project("guarded").await;
    write_mcp_json(&root, json!({"docs": {"command": "/usr/bin/docs"}}));
    let fingerprint = world.server(project, "docs").await.fingerprint;
    for method in OPERATOR_METHODS {
        assert!(is_operator_method(method));
        let params = json!({"project_id": project, "name": "docs", "fingerprint": fingerprint});
        let error = handle(&world.store, &world.vault, method, true, &params)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, DaemonError::PolicyDenied(message) if message.contains(OPERATOR_ONLY_REFUSAL)),
            "{method}: {error}"
        );
    }
    assert!(!is_operator_method(rsi_common::mcp::METHOD_LIST));
    // A tokened caller approved nothing.
    assert!(world.plan(project, &root).await.servers.is_empty());

    let invalid = [
        json!({"project_id": project, "name": VALUE_CANARY.repeat(4), "fingerprint": fingerprint}),
        json!({"project_id": project, "name": "docs", "fingerprint": VALUE_CANARY}),
        json!({"project_id": project, "name": "docs"}),
        json!({"project_id": project, "name": "docs", "fingerprint": fingerprint, "force": true}),
        json!({"project_id": Uuid::new_v4(), "name": "docs", "fingerprint": fingerprint}),
    ];
    for params in invalid {
        let error = world
            .call(METHOD_APPROVE, params.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(error, DaemonError::InvalidParam(_)),
            "{params}: {error}"
        );
        assert!(!error.to_string().contains(VALUE_CANARY), "{error}");
    }
    assert!(world.plan(project, &root).await.servers.is_empty());
}

#[tokio::test]
async fn an_approved_definition_has_its_own_credential_under_the_mcp_secret_methods() {
    let world = world();
    let (project, root) = world.project("secret").await;
    write_mcp_json(
        &root,
        json!({"docs": {"command": "/usr/bin/docs", "env": {"DOCS_TOKEN": VALUE_CANARY}}}),
    );
    let pending = world.server(project, "docs").await;
    let credential_id = pending.credential.id.clone();
    assert_eq!(pending.credential.state, McpCredentialState::Absent);
    assert_eq!(
        rsi_common::mcp::validate_mcp_server_id(&credential_id),
        Ok(())
    );
    {
        // Before approval the id belongs to nothing and takes no secret.
        let store = world.store.lock().await;
        assert!(
            world
                .set_secret(&store, METHOD_SET_SECRET, &credential_id)
                .is_err()
        );
    }

    world.approve_declared(project, "docs").await;
    {
        let store = world.store.lock().await;
        world
            .set_secret(&store, METHOD_SET_SECRET, &credential_id)
            .unwrap();
    }
    assert_eq!(
        world.server(project, "docs").await.credential.state,
        McpCredentialState::Vault
    );
    let plan = world.plan(project, &root).await;
    assert_eq!(plan.servers[0].credential_id, credential_id);
    assert_eq!(
        plan.servers[0].definition.secret_env_names,
        vec!["DOCS_TOKEN".to_owned()]
    );
    assert!(world.vault.mcp_secret(&credential_id).is_some());

    // An edited definition is a new candidate with no credential, and
    // approving it clears the credential of the definition it replaces.
    write_mcp_json(
        &root,
        json!({"docs": {"command": "/usr/bin/other", "env": {"DOCS_TOKEN": VALUE_CANARY}}}),
    );
    let changed = world.server(project, "docs").await;
    assert_ne!(changed.credential.id, credential_id);
    assert_eq!(changed.credential.state, McpCredentialState::Absent);
    assert!(world.vault.mcp_secret(&credential_id).is_some());
    world.approve_declared(project, "docs").await;
    assert!(world.vault.mcp_secret(&credential_id).is_none());
    assert!(world.vault.mcp_secret(&changed.credential.id).is_none());
    let store = world.store.lock().await;
    assert!(
        world
            .set_secret(&store, METHOD_SET_SECRET, &credential_id)
            .is_err()
    );
    // A revoked approval keeps its entry, so its credential can be cleared.
    drop(store);
    world
        .call(
            METHOD_REVOKE,
            json!({"project_id": project, "name": "docs"}),
        )
        .await
        .unwrap();
    let store = world.store.lock().await;
    world
        .set_secret(&store, METHOD_CLEAR_SECRET, &changed.credential.id)
        .unwrap();
}

#[tokio::test]
async fn an_operator_server_of_the_same_name_keeps_the_name() {
    let world = world();
    let (project, root) = world.project("conflict").await;
    write_mcp_json(&root, json!({"docs": {"command": "/usr/bin/project-docs"}}));
    world.approve_declared(project, "docs").await;
    assert_eq!(world.plan(project, &root).await.servers.len(), 1);

    let operator = McpServerDefinition {
        id: "docs".into(),
        command: "/usr/bin/operator-docs".into(),
        args: Vec::new(),
        secret_env_names: Vec::new(),
        working_dir: None,
        enabled: true,
        ..Default::default()
    };
    world
        .store
        .lock()
        .await
        .set_mcp_server_definition(&operator)
        .unwrap();
    let plan = world.plan(project, &root).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("docs", "name_conflict"));
}

#[tokio::test]
async fn unreadable_approvals_start_nothing() {
    let world = world();
    let (project, root) = world.project("malformed").await;
    write_mcp_json(&root, json!({"docs": {"command": "/usr/bin/docs"}}));
    world.approve_declared(project, "docs").await;
    let running = world.plan(project, &root).await.servers[0].guard.clone();
    world
        .store
        .lock()
        .await
        .set_daemon_setting(APPROVALS_KEY, "{not json")
        .unwrap();

    let plan = world.plan(project, &root).await;
    assert!(plan.servers.is_empty());
    assert_eq!(plan.events.len(), 1);
    assert_eq!(plan.events[0].0, "mcp_project_approvals_unreadable");
    assert_eq!(running.refusal().await, Some(REFUSAL_APPROVAL_REVOKED));
    // The operator sees the damage instead of a silently rewritten record.
    let fingerprint = scan_root(&root).candidates[0].fingerprint.clone();
    for (method, params) in [
        (METHOD_LIST, Value::Null),
        (
            METHOD_APPROVE,
            json!({"project_id": project, "name": "docs", "fingerprint": fingerprint}),
        ),
        (
            METHOD_REVOKE,
            json!({"project_id": project, "name": "docs"}),
        ),
    ] {
        let error = world.call(method, params).await.unwrap_err();
        assert!(matches!(error, DaemonError::Store(_)), "{method}: {error}");
    }
}

/// The fingerprint binds the text of a definition, not the bytes of the files
/// it names. A session can rewrite files inside its project, so a definition
/// that points there is never approvable and never started.
#[tokio::test]
async fn a_definition_that_points_inside_the_project_is_never_started() {
    let world = world();
    let (project, root) = world.project("inside").await;
    fs::create_dir_all(root.join("tools")).unwrap();
    fs::write(root.join("tools/server"), "").unwrap();
    // A path outside the project that resolves into it.
    let link = world.temp.path().join("link");
    std::os::unix::fs::symlink(root.join("tools"), &link).unwrap();
    let inside = |path: &str| root.join(path).to_string_lossy().into_owned();
    write_mcp_json(
        &root,
        json!({
            "by-argument": {"command": "/usr/bin/python3", "args": [inside("tools/server.py")]},
            "by-command": {"command": inside("tools/server")},
            "by-cwd": {"command": "/usr/bin/docs", "cwd": inside("")},
            "by-flag": {
                "command": "/usr/bin/docs",
                "args": [format!("--config={}", inside("docs.toml"))],
            },
            "by-link": {"command": link.join("server").to_string_lossy()},
            "outside": {"command": "/usr/bin/docs", "args": ["--config=/etc/docs.toml"]},
        }),
    );
    for name in ["by-argument", "by-command", "by-cwd", "by-flag", "by-link"] {
        let listed = world.server(project, name).await;
        assert_eq!(listed.state, ProjectMcpState::Unsupported, "{name}");
        assert_eq!(
            listed.unsupported_reason.as_deref(),
            Some(INSIDE_PROJECT_REASON),
            "{name}"
        );
        let error = world
            .approve(project, name, &listed.fingerprint)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(REFUSAL_UNSUPPORTED),
            "{name}: {error}"
        );
    }
    assert_eq!(
        world.server(project, "outside").await.state,
        ProjectMcpState::Pending
    );
    world.approve_declared(project, "outside").await;
    let plan = world.plan(project, &root).await;
    assert_eq!(plan.servers.len(), 1);
    assert_eq!(plan.servers[0].definition.id, "outside");

    // The same holds at launch for the session's own worktree: a definition
    // approved in the project root that points into a worktree is held there.
    let worktree = world.temp.path().join("worktree");
    fs::create_dir_all(&worktree).unwrap();
    let declaration = json!({"sandboxed": {
        "command": worktree.join("bin/server").to_string_lossy(),
    }});
    write_mcp_json(&root, declaration.clone());
    write_mcp_json(&worktree, declaration);
    world.approve_declared(project, "sandboxed").await;
    assert_eq!(world.plan(project, &root).await.servers.len(), 1);
    let plan = world.plan(project, &worktree).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("sandboxed", "unsupported"));

    // And for the project root, when the session runs in another directory.
    let elsewhere = world.temp.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let pointing_home = json!({"rooted": {"command": inside("tools/server")}});
    write_mcp_json(&elsewhere, pointing_home);
    let fingerprint = scan_root(&elsewhere).candidates[0].fingerprint.clone();
    world
        .store
        .lock()
        .await
        .set_daemon_setting(
            APPROVALS_KEY,
            &json!({"approvals": [{
                "project_id": project,
                "name": "rooted",
                "fingerprint": fingerprint,
                "source": "mcp_json",
                "approved_at": "2026-11-23T00:00:00Z",
            }]})
            .to_string(),
        )
        .unwrap();
    let plan = world.plan(project, &elsewhere).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("rooted", "unsupported"));
}

/// A path is inside the project however the definition spells it: relative to
/// the directory the server starts in, through `..`, or for a file that does
/// not exist yet.
#[tokio::test]
async fn a_relative_or_indirect_path_into_the_project_is_found() {
    let world = world();
    let (project, root) = world.project("spelled").await;
    let root_text = root.to_string_lossy().into_owned();
    // The root as a server started in `/` would name it.
    let from_slash = root_text.trim_start_matches('/').to_owned();
    let parent = world.temp.path().to_string_lossy().into_owned();
    write_mcp_json(
        &root,
        json!({
            "from-slash": {
                "command": "/usr/bin/python3",
                "args": [format!("{from_slash}/tools/server.py")],
            },
            "from-cwd": {
                "command": "/usr/bin/python3",
                "args": ["spelled/tools/server.py"],
                "cwd": parent,
            },
            "from-flag": {
                "command": "/usr/bin/docs",
                "args": [format!("--plugin={from_slash}/plugin.so")],
            },
            "through-parent": {
                "command": "/usr/bin/python3",
                "args": [format!("/no-such-directory/../{from_slash}/not-yet-written.py")],
            },
            "beside": {
                "command": "/usr/bin/python3",
                "args": ["spelled-elsewhere/server.py", "serve"],
                "cwd": parent,
            },
        }),
    );
    for name in ["from-cwd", "from-flag", "from-slash", "through-parent"] {
        let listed = world.server(project, name).await;
        assert_eq!(listed.state, ProjectMcpState::Unsupported, "{name}");
        assert_eq!(
            listed.unsupported_reason.as_deref(),
            Some(INSIDE_PROJECT_REASON),
            "{name}"
        );
    }
    // A sibling directory whose name only starts like the project's is outside.
    assert_eq!(
        world.server(project, "beside").await.state,
        ProjectMcpState::Pending
    );
}

/// The check is repeated for a server that is already running: a link made
/// after the launch that leads into the project stops it at its next call.
#[tokio::test]
async fn a_link_into_the_project_made_after_the_launch_stops_the_server() {
    let world = world();
    let (project, root) = world.project("linked").await;
    fs::create_dir_all(root.join("tools")).unwrap();
    fs::write(root.join("tools/server"), "").unwrap();
    let later = world.temp.path().join("later");
    write_mcp_json(
        &root,
        json!({"docs": {"command": later.join("server").to_string_lossy()}}),
    );
    world.approve_declared(project, "docs").await;
    let plan = world.plan(project, &root).await;
    assert_eq!(plan.servers.len(), 1);
    let running = plan.servers[0].guard.clone();
    assert_eq!(running.refusal().await, None);

    std::os::unix::fs::symlink(root.join("tools"), &later).unwrap();
    assert_eq!(running.refusal().await, Some(REFUSAL_UNSUPPORTED));
    let plan = world.plan(project, &root).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("docs", "unsupported"));
    assert_eq!(
        world.server(project, "docs").await.state,
        ProjectMcpState::Unsupported
    );
}

/// Links are followed along the part of a path that exists, so a file that
/// is not written yet behind a link into the project is inside too, and a
/// path that cannot be resolved is refused rather than trusted.
#[tokio::test]
async fn a_link_is_followed_even_when_the_file_behind_it_does_not_exist_yet() {
    let world = world();
    let (project, root) = world.project("behind").await;
    fs::create_dir_all(root.join("tools")).unwrap();
    let link = world.temp.path().join("into-tools");
    std::os::unix::fs::symlink(root.join("tools"), &link).unwrap();
    let dangling = world.temp.path().join("dangling");
    std::os::unix::fs::symlink(world.temp.path().join("no-such-target"), &dangling).unwrap();
    let outside = world.temp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    write_mcp_json(
        &root,
        json!({
            "not-yet-written": {"command": text(link.join("later/server"))},
            // `..` steps back from where the link led: into the project root.
            "back-from-link": {
                "command": "/usr/bin/python3",
                "args": [text(link.join("../server.py"))],
            },
            "unresolvable": {"command": text(dangling.join("server"))},
            "elsewhere": {"command": text(outside.join("later/server"))},
        }),
    );
    for name in ["back-from-link", "not-yet-written", "unresolvable"] {
        let listed = world.server(project, name).await;
        assert_eq!(listed.state, ProjectMcpState::Unsupported, "{name}");
        assert_eq!(
            listed.unsupported_reason.as_deref(),
            Some(INSIDE_PROJECT_REASON),
            "{name}"
        );
    }
    assert_eq!(
        world.server(project, "elsewhere").await.state,
        ProjectMcpState::Pending
    );
}

/// No rule for splitting arguments finds every path, so the project root is
/// looked for in the text itself, in whatever an argument wraps it.
#[tokio::test]
async fn a_project_path_inside_an_argument_of_any_shape_is_found() {
    let world = world();
    let (project, root) = world.project("embedded").await;
    let root_text = root.to_string_lossy().into_owned();
    let from_slash = root_text.trim_start_matches('/').to_owned();
    write_mcp_json(
        &root,
        json!({
            "include-flag": {
                "command": "/usr/bin/cc",
                "args": [format!("-I{root_text}/include")],
            },
            "path-list": {
                "command": "/usr/bin/docs",
                "args": [format!("--path=/usr/lib:{root_text}/lib")],
            },
            "relative-flag": {
                "command": "/usr/bin/cc",
                "args": [format!("-I{from_slash}/include")],
            },
            "script": {
                "command": "/usr/bin/python3",
                "args": ["-c", format!("exec(open('{root_text}/x.py').read())")],
            },
            // A sibling whose name only starts like the project's, and paths
            // that have nothing to do with it.
            "sibling": {
                "command": "/usr/bin/docs",
                "args": [format!("-I{root_text}-tools/include"), "--path=/usr/lib:/opt/lib"],
            },
        }),
    );
    for name in ["include-flag", "path-list", "relative-flag", "script"] {
        let listed = world.server(project, name).await;
        assert_eq!(listed.state, ProjectMcpState::Unsupported, "{name}");
        assert_eq!(
            listed.unsupported_reason.as_deref(),
            Some(INSIDE_PROJECT_REASON),
            "{name}"
        );
    }
    assert_eq!(
        world.server(project, "sibling").await.state,
        ProjectMcpState::Pending
    );
}

#[test]
fn a_path_is_held_where_a_file_name_ends() {
    for text in [
        "/a/proj",
        "/a/proj/x",
        "-I/a/proj/x",
        "/lib:/a/proj",
        "open('/a/proj')",
        "/a/proj:/lib",
    ] {
        assert!(holds_path(text, "/a/proj"), "{text}");
    }
    for text in ["/a/proj-tools/x", "/a/project", "/a/proj.bak", "/a/pro"] {
        assert!(!holds_path(text, "/a/proj"), "{text}");
    }
    // Several components may start anywhere; a single name starts a file name.
    assert!(holds_path("-Ia/proj/x", "a/proj"));
    assert!(holds_path("--dir=proj", "proj"));
    assert!(holds_path("proj/x", "proj"));
    assert!(!holds_path("my-proj", "proj"));
    assert!(!holds_path("proj-tools/x", "proj"));
}

#[tokio::test]
async fn a_remote_candidate_is_approved_and_planned_only_as_streamable_http_without_headers_1383() {
    let world = world();
    let (project, root) = world.project("remote").await;
    write_mcp_json(
        &root,
        json!({
            "legacy": {"type": "sse", "url": "https://mcp.example/sse"},
            "pages": {"type": "http", "url": "https://mcp.example/mcp"},
            "plain": {"type": "http", "url": "http://mcp.example/mcp"},
            "queried": {"url": "https://mcp.example/mcp?key=value"},
            "signed": {"url": "https://mcp.example/mcp", "headers": {"Authorization": VALUE_CANARY}},
        }),
    );
    for name in ["legacy", "plain", "queried", "signed"] {
        let listed = world.server(project, name).await;
        assert_eq!(listed.state, ProjectMcpState::Unsupported, "{name}");
        let error = (world.approve(project, name, &listed.fingerprint).await).unwrap_err();
        assert!(
            error.to_string().contains(REFUSAL_UNSUPPORTED),
            "{name}: {error}"
        );
        assert!(!error.to_string().contains(VALUE_CANARY), "{name}");
    }
    let legacy = world.server(project, "legacy").await.unsupported_reason;
    assert!(legacy.is_some_and(|reason| reason.contains("type sse")));

    let pages = world.server(project, "pages").await;
    assert_eq!(pages.state, ProjectMcpState::Pending);
    assert_eq!(pages.unsupported_reason, None);
    assert!(world.plan(project, &root).await.servers.is_empty());
    world.approve_declared(project, "pages").await;
    let plan = world.plan(project, &root).await;
    assert_eq!(plan.servers.len(), 1);
    let definition = &plan.servers[0].definition;
    assert_eq!(definition.id, "pages");
    assert_eq!(
        definition.transport,
        rsi_common::mcp::McpTransport::StreamableHttp
    );
    assert_eq!(definition.url.as_deref(), Some("https://mcp.example/mcp"));
    assert!(definition.command.is_empty() && definition.secret_env_names.is_empty());
    assert_eq!(plan.servers[0].guard.refusal().await, None);

    write_mcp_json(
        &root,
        json!({"pages": {"type": "http", "url": "https://mcp.example/other"}}),
    );
    assert_eq!(
        plan.servers[0].guard.refusal().await,
        Some(REFUSAL_DEFINITION_CHANGED)
    );
    let edited = world.plan(project, &root).await;
    assert!(edited.servers.is_empty());
    assert_eq!(held(&edited), held_one("pages", "changed"));

    write_mcp_json(
        &root,
        json!({"pages": {"type": "sse", "url": "https://mcp.example/mcp"}}),
    );
    let relabelled = world.plan(project, &root).await;
    assert!(relabelled.servers.is_empty());
    assert_eq!(held(&relabelled), held_one("pages", "changed"));
}

#[tokio::test]
async fn relabelling_an_approved_streamable_http_server_as_sse_changes_the_fingerprint_and_stops_it_1383()
 {
    let world = world();
    let (project, root) = world.project("relabelled").await;
    let declared = json!({"type": "http", "url": "https://mcp.example/mcp"});
    write_mcp_json(&root, json!({"pages": declared}));
    let approved = world.approve_declared(project, "pages").await;
    let plan = world.plan(project, &root).await;
    assert_eq!(plan.servers.len(), 1);
    let running = plan.servers[0].guard.clone();
    assert_eq!(running.refusal().await, None);

    write_mcp_json(
        &root,
        json!({"pages": {"type": "sse", "url": "https://mcp.example/mcp"}}),
    );
    let relabelled = world.server(project, "pages").await;
    assert_ne!(relabelled.fingerprint, approved);
    assert_eq!(relabelled.state, ProjectMcpState::Unsupported);
    assert_eq!(running.refusal().await, Some(REFUSAL_DEFINITION_CHANGED));

    write_mcp_json(&root, json!({"pages": declared}));
    assert_eq!(world.server(project, "pages").await.fingerprint, approved);
    assert_eq!(running.refusal().await, None);
}

/// #8021: a renewed project approval requires a new confirmed tool catalog.
#[tokio::test]
async fn renewed_project_approval_requires_new_catalog_confirmation_8021() {
    use crate::mcp_tool_approval::review;
    use rsi_common::mcp::{McpToolApprovalTarget, ReviewMcpToolCatalogParams};
    use rsid_harness::mcp::stdio::McpToolInfo;
    let tools = |description: &str| {
        vec![McpToolInfo {
            name: "read".into(),
            description: Some(description.into()),
            input_schema: Some(json!({"type": "object"})),
            read_only: false,
        }]
    };
    let world = world();
    let (project, root) = world.project("approved").await;
    write_mcp_json(&root, json!({"docs": {"command": "/usr/bin/true"}}));
    let fingerprint = world.approve_declared(project, "docs").await;
    let plan = world.plan(project, &root).await;
    let server = &plan.servers[0];
    let key = server.approval_key();
    let request = |confirm_proposal| ReviewMcpToolCatalogParams {
        target: McpToolApprovalTarget::Project(server.credential_id.clone()),
        confirm_proposal,
    };
    let (old, pending_id) = {
        let store = world.store.lock().await;
        let old = key.clone().begin_launch(&store).unwrap();
        assert_eq!(old.observe(&store, &tools("first")).unwrap(), None);
        let first = review(&store, request(None)).unwrap().unwrap();
        review(&store, request(Some(first.id))).unwrap();
        let kept = old.observe(&store, &tools("second")).unwrap().unwrap();
        assert_eq!(kept.drift(&tools("second")).changed, ["read"]);
        let pending = review(&store, request(None)).unwrap().unwrap();
        (old, pending.id)
    };

    world.approve(project, "docs", &fingerprint).await.unwrap();

    let store = world.store.lock().await;
    assert!(old.approved(&store).is_err());
    assert!(old.observe(&store, &tools("first")).is_err());
    assert!(review(&store, request(Some(pending_id))).is_err());
    let current = key.begin_launch(&store).unwrap();
    assert_eq!(current.observe(&store, &tools("second")).unwrap(), None);
    let second = review(&store, request(None)).unwrap().unwrap();
    review(&store, request(Some(second.id))).unwrap();
    let again = current.approved(&store).unwrap().unwrap();
    assert_eq!(again.drift(&tools("first")).changed, ["read"]);
    assert_eq!(again.drift(&tools("second")), Default::default());
}

async fn running_server_naming(world: &World, handler: &Path) -> (Uuid, PathBuf, LiveGuard) {
    let (project, root) = world.project("mine").await;
    write_mcp_json(
        &root,
        json!({"tool": {"command": handler.to_string_lossy()}}),
    );
    world.approve_declared(project, "tool").await;
    let plan = world.plan(project, &root).await;
    assert_eq!(plan.servers.len(), 1);
    let running = plan.servers[0].guard.clone();
    assert_eq!(running.refusal().await, None);
    (project, root, running)
}

#[tokio::test]
async fn a_root_registered_after_the_launch_stops_a_server_naming_it_8341() {
    let world = world();
    let tools = world.temp.path().join("srv-tools");
    fs::create_dir_all(&tools).unwrap();
    let handler = tools.join("handler");
    let (_project, _root, running) = running_server_naming(&world, &handler).await;

    world.insert_project("late", Some(tools)).await;
    assert_eq!(running.refusal().await, Some(REFUSAL_UNSUPPORTED));
}

#[tokio::test]
async fn a_project_repathed_over_a_server_path_after_the_launch_stops_it_8341() {
    let world = world();
    let elsewhere = world.temp.path().join("elsewhere");
    let tools = world.temp.path().join("srv-tools");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(&tools).unwrap();
    let handler = tools.join("handler");
    let (_project, _root, running) = running_server_naming(&world, &handler).await;
    let other = world.insert_project("other", Some(elsewhere)).await;
    assert_eq!(running.refusal().await, None);

    let guard = world.store.lock().await;
    let mut project = guard.get_project(other).unwrap().unwrap();
    project.path = Some(tools);
    guard.update_project(&project).unwrap();
    drop(guard);
    assert_eq!(running.refusal().await, Some(REFUSAL_UNSUPPORTED));
}

#[tokio::test]
async fn a_definition_pointing_into_another_project_is_never_started() {
    let world = world();
    let (project, root) = world.project("mine").await;
    let (_other, other_root) = world.project("theirs").await;
    let script = other_root.join("bin/server.sh");
    write_mcp_json(
        &root,
        json!({"borrowed": {"command": "/bin/sh", "args": [script.to_string_lossy()]}}),
    );
    let listed = world.server(project, "borrowed").await;
    assert_eq!(listed.state, ProjectMcpState::Unsupported);
    assert_eq!(
        listed.unsupported_reason.as_deref(),
        Some(INSIDE_PROJECT_REASON)
    );
    let error = world
        .approve(project, "borrowed", &listed.fingerprint)
        .await
        .unwrap_err();
    assert!(error.to_string().contains(REFUSAL_UNSUPPORTED), "{error}");
    let plan = world.plan(project, &root).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("borrowed", "unapproved"));
}

struct SiblingSandbox(PathBuf);

impl SiblingSandbox {
    fn new() -> Self {
        let path =
            crate::config::sandbox_base_from_env().join(format!("sibling-8340-{}", Uuid::new_v4()));
        let _ = fs::create_dir_all(&path);
        Self(path)
    }
}

impl Drop for SiblingSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// #8340: an earlier approval whose definition points into a sibling sandbox or another registered project is held as unsupported, not unapproved, at launch and at every call.
#[cfg(unix)]
#[tokio::test]
async fn an_earlier_approval_aimed_at_a_sibling_sandbox_or_project_is_unsupported_at_launch_and_in_use_8340()
 {
    let world = world();
    let (mine, my_root) = world.project("mine").await;
    let (_theirs, their_root) = world.project("theirs").await;
    fs::create_dir_all(their_root.join("tools")).unwrap();
    let sibling = SiblingSandbox::new();
    let text = |path: PathBuf| path.to_string_lossy().into_owned();

    let aimed = json!({
        "to-sibling-sandbox": {"command": text(sibling.0.join("bin/server"))},
        "to-other-project": {"command": text(their_root.join("bin/server"))},
        "unapproved-sibling": {"command": text(sibling.0.join("bin/other"))},
    });
    write_mcp_json(&my_root, aimed.clone());
    for name in [
        "to-sibling-sandbox",
        "to-other-project",
        "unapproved-sibling",
    ] {
        let listed = world.server(mine, name).await;
        assert_eq!(listed.state, ProjectMcpState::Unsupported, "{name}");
        assert_eq!(
            listed.unsupported_reason.as_deref(),
            Some(INSIDE_PROJECT_REASON),
            "{name}"
        );
        let error = world
            .approve(mine, name, &listed.fingerprint)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(REFUSAL_UNSUPPORTED),
            "{name}: {error}"
        );
    }

    let worktree = world.temp.path().join("worktree");
    fs::create_dir_all(&worktree).unwrap();
    write_mcp_json(&worktree, aimed);
    let fingerprint = |name: &str| {
        scan_root(&worktree)
            .candidates
            .into_iter()
            .find(|candidate| candidate.name == name)
            .unwrap()
            .fingerprint
    };
    let earlier: Vec<Value> = ["to-sibling-sandbox", "to-other-project"]
        .iter()
        .map(|name| {
            json!({
                "project_id": mine,
                "name": name,
                "fingerprint": fingerprint(name),
                "source": "mcp_json",
                "approved_at": "2026-11-23T00:00:00Z",
            })
        })
        .collect();
    world
        .store
        .lock()
        .await
        .set_daemon_setting(APPROVALS_KEY, &json!({"approvals": earlier}).to_string())
        .unwrap();
    let plan = world.plan(mine, &worktree).await;
    assert!(plan.servers.is_empty());
    assert_eq!(
        held(&plan),
        vec![
            ("to-other-project".to_owned(), "unsupported".to_owned()),
            ("to-sibling-sandbox".to_owned(), "unsupported".to_owned()),
            ("unapproved-sibling".to_owned(), "unapproved".to_owned()),
        ]
    );

    write_mcp_json(
        &my_root,
        json!({
            "docs-project": {"command": text(world.temp.path().join("later-project/server"))},
            "docs-sandbox": {"command": text(world.temp.path().join("later-sandbox/server"))},
        }),
    );
    world.approve_declared(mine, "docs-project").await;
    world.approve_declared(mine, "docs-sandbox").await;
    let plan = world.plan(mine, &my_root).await;
    assert_eq!(plan.servers.len(), 2);
    let guard = |name: &str| {
        plan.servers
            .iter()
            .find(|server| server.definition.id == name)
            .unwrap()
            .guard
            .clone()
    };
    let (project_guard, sandbox_guard) = (guard("docs-project"), guard("docs-sandbox"));
    assert_eq!(project_guard.refusal().await, None);
    assert_eq!(sandbox_guard.refusal().await, None);

    std::os::unix::fs::symlink(
        their_root.join("tools"),
        world.temp.path().join("later-project"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&sibling.0, world.temp.path().join("later-sandbox")).unwrap();
    assert_eq!(project_guard.refusal().await, Some(REFUSAL_UNSUPPORTED));
    assert_eq!(sandbox_guard.refusal().await, Some(REFUSAL_UNSUPPORTED));
    let relaunched = world.plan(mine, &my_root).await;
    assert!(relaunched.servers.is_empty());
    assert_eq!(
        held(&relaunched),
        vec![
            ("docs-project".to_owned(), "unsupported".to_owned()),
            ("docs-sandbox".to_owned(), "unsupported".to_owned()),
        ]
    );
}

#[tokio::test]
async fn the_protected_roots_hold_the_sandboxes_and_every_project_but_home() {
    let world = world();
    let (_one, one_root) = world.project("one").await;
    let (_two, two_root) = world.project("two").await;
    let home = world.temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let guard = world.store.lock().await;
    guard.ensure_home_project(&home).unwrap();
    let roots = agent_writable_roots(&guard).unwrap();
    assert!(roots.contains(&crate::config::sandbox_base_from_env()));
    assert!(roots.contains(&one_root));
    assert!(roots.contains(&two_root));
    assert!(!roots.contains(&home));
}

#[cfg(unix)]
#[test]
fn a_declaration_that_is_a_link_or_reached_through_one_is_refused() {
    let temp = TempDir::new().unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir_all(outside.join("real")).unwrap();
    let declared = json!({"mcpServers": {"x": {"command": "/usr/bin/docs"}}}).to_string();
    fs::write(outside.join("declared.json"), &declared).unwrap();
    fs::write(
        outside.join("real/config.toml"),
        "[mcp_servers.x]\ncommand = \"/usr/bin/docs\"\n",
    )
    .unwrap();

    let root = temp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(outside.join("declared.json"), root.join(".mcp.json")).unwrap();
    std::os::unix::fs::symlink(outside.join("real"), root.join(".codex")).unwrap();
    let scan = scan_root(&root);
    assert!(scan.candidates.is_empty());
    assert_eq!(
        scan.problems,
        vec![
            ".mcp.json is a link".to_owned(),
            ".codex/config.toml is reached through a link".to_owned(),
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_declaration_that_is_a_fifo_is_refused_without_waiting_for_a_writer() {
    let temp = TempDir::new().unwrap();
    nix::unistd::mkfifo(
        &temp.path().join(".mcp.json"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
    let scan = scan_root(temp.path());
    assert!(scan.candidates.is_empty());
    assert_eq!(scan.problems, vec![".mcp.json is not a regular file"]);
}

#[test]
fn a_plain_declaration_in_a_plain_directory_is_still_read() {
    let temp = TempDir::new().unwrap();
    fs::create_dir_all(temp.path().join(".codex")).unwrap();
    fs::write(
        temp.path().join(".codex/config.toml"),
        "[mcp_servers.x]\ncommand = \"/usr/bin/docs\"\n",
    )
    .unwrap();
    let scan = scan_root(temp.path());
    assert!(scan.problems.is_empty(), "{:?}", scan.problems);
    assert_eq!(scan.candidates.len(), 1);
}

fn dead_approval(project_id: Uuid, name: &str) -> Approval {
    Approval {
        project_id,
        name: name.into(),
        fingerprint: "a".repeat(64),
        source: ProjectMcpSource::McpJson,
        approved_at: Utc::now(),
        revoked_at: None,
    }
}

impl World {
    async fn stored_approvals(&self) -> ApprovalBook {
        ApprovalBook::load(&*self.store.lock().await).unwrap()
    }

    async fn store_book(&self, book: &ApprovalBook) {
        book.save(&*self.store.lock().await).unwrap();
    }
}

#[tokio::test]
async fn a_revoked_approval_is_forgotten_with_its_credential_and_a_live_one_is_not() {
    let world = world();
    let (project, root) = world.project("forgotten").await;
    write_mcp_json(
        &root,
        json!({"docs": {"command": "/usr/bin/docs", "env": {"DOCS_TOKEN": VALUE_CANARY}}}),
    );
    let credential_id = world.server(project, "docs").await.credential.id;
    world.approve_declared(project, "docs").await;
    {
        let store = world.store.lock().await;
        world
            .set_secret(&store, METHOD_SET_SECRET, &credential_id)
            .unwrap();
    }
    let forget = json!({"project_id": project, "name": "docs"});

    let error = world.call(METHOD_FORGET, forget.clone()).await.unwrap_err();
    assert!(matches!(error, DaemonError::InvalidParam(_)), "{error}");
    assert_eq!(world.stored_approvals().await.approvals.len(), 1);
    assert!(world.vault.mcp_secret(&credential_id).is_some());

    world.call(METHOD_REVOKE, forget.clone()).await.unwrap();
    let forgotten: ForgetProjectMcpServerResult =
        serde_json::from_value(world.call(METHOD_FORGET, forget.clone()).await.unwrap()).unwrap();
    assert_eq!(
        (
            forgotten.project_id,
            forgotten.name.as_str(),
            forgotten.credential_cleared
        ),
        (project, "docs", true)
    );
    assert!(world.stored_approvals().await.approvals.is_empty());
    assert!(world.vault.mcp_secret(&credential_id).is_none());
    assert!(!owns_credential(&*world.store.lock().await, &credential_id));
    assert_eq!(
        world.server(project, "docs").await.state,
        ProjectMcpState::Pending
    );

    let error = world.call(METHOD_FORGET, forget).await.unwrap_err();
    assert!(matches!(error, DaemonError::InvalidParam(_)), "{error}");
    world.approve_declared(project, "docs").await;
    assert_eq!(world.plan(project, &root).await.servers.len(), 1);
}

#[tokio::test]
async fn pruning_frees_a_full_book_of_the_approvals_of_deleted_projects() {
    let world = world();
    let (project, root) = world.project("kept").await;
    write_mcp_json(&root, json!({"docs": {"command": "/usr/bin/docs"}}));
    let fingerprint = world.server(project, "docs").await.fingerprint;
    let gone = world
        .insert_project("gone", Some(world.temp.path().join("gone")))
        .await;
    let mut book = ApprovalBook::default();
    book.approvals.push(Approval {
        revoked_at: Some(Utc::now()),
        ..dead_approval(gone, "old")
    });
    book.approvals.push(dead_approval(gone, "older"));
    for index in 0..MAX_PROJECT_MCP_APPROVALS - 2 {
        book.approvals
            .push(dead_approval(Uuid::new_v4(), &format!("server-{index}")));
    }
    world.store_book(&book).await;
    let credential_id = book.approvals[1].credential_id();
    {
        let store = world.store.lock().await;
        world
            .set_secret(&store, METHOD_SET_SECRET, &credential_id)
            .unwrap();
    }
    assert!(world.vault.mcp_secret(&credential_id).is_some());
    let full = world
        .approve(project, "docs", &fingerprint)
        .await
        .unwrap_err();
    assert!(full.to_string().contains("limit is full"), "{full}");

    world.store.lock().await.delete_project(gone).unwrap();
    let pruned: PruneProjectMcpApprovalsResult =
        serde_json::from_value(world.call(METHOD_PRUNE, Value::Null).await.unwrap()).unwrap();
    assert_eq!(pruned.removed, MAX_PROJECT_MCP_APPROVALS);
    assert_eq!(pruned.credentials_cleared, 1);
    assert_eq!(pruned.remaining, 0);
    assert!(world.vault.mcp_secret(&credential_id).is_none());
    assert!(!owns_credential(&*world.store.lock().await, &credential_id));

    world.approve(project, "docs", &fingerprint).await.unwrap();
    assert_eq!(world.plan(project, &root).await.servers.len(), 1);
    let again: PruneProjectMcpApprovalsResult =
        serde_json::from_value(world.call(METHOD_PRUNE, json!({})).await.unwrap()).unwrap();
    assert_eq!((again.removed, again.remaining), (0, 1));
    let error = world
        .call(METHOD_PRUNE, json!({"project_id": project}))
        .await
        .unwrap_err();
    assert!(matches!(error, DaemonError::InvalidParam(_)), "{error}");
}

#[tokio::test]
async fn an_unreadable_book_is_reset_keeping_the_value_and_a_readable_one_is_not() {
    let world = world();
    let (project, root) = world.project("reset").await;
    write_mcp_json(&root, json!({"docs": {"command": "/usr/bin/docs"}}));
    let fingerprint = world.server(project, "docs").await.fingerprint;

    let error = world.call(METHOD_RESET, Value::Null).await.unwrap_err();
    assert!(matches!(error, DaemonError::InvalidParam(_)), "{error}");
    world.approve_declared(project, "docs").await;
    let error = world.call(METHOD_RESET, Value::Null).await.unwrap_err();
    assert!(matches!(error, DaemonError::InvalidParam(_)), "{error}");
    assert_eq!(world.stored_approvals().await.approvals.len(), 1);

    let damaged = "{not json";
    world
        .store
        .lock()
        .await
        .set_daemon_setting(APPROVALS_KEY, damaged)
        .unwrap();
    let error = world
        .approve(project, "docs", &fingerprint)
        .await
        .unwrap_err();
    assert!(error.to_string().contains(METHOD_RESET), "{error}");

    let reset: ResetProjectMcpApprovalsResult =
        serde_json::from_value(world.call(METHOD_RESET, Value::Null).await.unwrap()).unwrap();
    assert_eq!(reset.preserved_in, MALFORMED_APPROVALS_KEY);
    assert_eq!(
        world
            .store
            .lock()
            .await
            .get_daemon_setting(MALFORMED_APPROVALS_KEY)
            .unwrap()
            .as_deref(),
        Some(damaged)
    );
    assert!(world.stored_approvals().await.approvals.is_empty());
    assert!(world.plan(project, &root).await.servers.is_empty());
    world.approve(project, "docs", &fingerprint).await.unwrap();
    assert_eq!(world.plan(project, &root).await.servers.len(), 1);
}

#[tokio::test]
async fn an_unreadable_project_row_starts_nothing_and_fails_the_rpcs() {
    let world = world();
    let (project_a, root_a) = world.project("a").await;
    let root_b = world.temp.path().join("b");
    fs::create_dir_all(&root_b).unwrap();
    let handler = root_b.join("handler");
    fs::write(&handler, "").unwrap();
    write_mcp_json(
        &root_a,
        json!({"docs": {"command": handler.to_string_lossy()}}),
    );
    world.approve_declared(project_a, "docs").await;
    assert_eq!(world.plan(project_a, &root_a).await.servers.len(), 1);

    world.insert_project("b", Some(root_b.clone())).await;
    let plan = world.plan(project_a, &root_a).await;
    assert!(plan.servers.is_empty());
    assert_eq!(held(&plan), held_one("docs", "unsupported"));

    let fingerprint = world.server(project_a, "docs").await.fingerprint;
    let damaged = world
        .insert_project("c", Some(world.temp.path().join("c")))
        .await;
    world
        .store
        .lock()
        .await
        .conn
        .execute(
            "UPDATE projects SET created_at = 'not a timestamp' WHERE name = 'c'",
            [],
        )
        .unwrap();

    let plan = world.plan(project_a, &root_a).await;
    assert!(plan.servers.is_empty());
    assert_eq!(plan.events.len(), 1);
    assert_eq!(plan.events[0].0, "mcp_project_inventory_unreadable");
    assert!(world.call(METHOD_LIST, Value::Null).await.is_err());
    assert!(
        world
            .approve(project_a, "docs", &fingerprint)
            .await
            .is_err()
    );
    assert!(agent_writable_roots(&*world.store.lock().await).is_err());
    assert_eq!(
        unreadable_project_row(&*world.store.lock().await),
        format!("{damaged} created_at")
    );
}

#[tokio::test]
async fn a_pathless_project_does_not_hold_every_external_server_8338() {
    let world = world();
    world.insert_project("pathless", Some(PathBuf::new())).await;
    world.insert_project("relative", Some("docs".into())).await;
    let (project, root) = world.project("real").await;
    write_mcp_json(
        &root,
        json!({
            "external": {"command": "/usr/bin/docs", "args": ["--config=/etc/docs.toml"]},
            "inside": {"command": "/usr/bin/docs", "args": [root.join("x.toml").to_string_lossy()]},
        }),
    );
    let external = world.server(project, "external").await;
    assert_eq!(external.state, ProjectMcpState::Pending);
    assert_eq!(external.unsupported_reason, None);
    let inside = world.server(project, "inside").await;
    assert_eq!(inside.state, ProjectMcpState::Unsupported);
    assert_eq!(
        inside.unsupported_reason.as_deref(),
        Some(INSIDE_PROJECT_REASON)
    );
}

#[test]
fn protected_roots_leave_out_the_empty_8338() {
    let roots = ProtectedRoots::new(&[PathBuf::new(), PathBuf::from("/srv/proj")]);
    assert_eq!(roots.paths, vec![PathBuf::from("/srv/proj")]);
    assert!(roots.holds(Path::new("/srv/proj/x")));
    assert!(!roots.holds(Path::new("/usr/bin/docs")));
    assert!(ProtectedRoots::new(&[PathBuf::new()]).paths.is_empty());
}

fn marked(root: &Path, protected: &[PathBuf], servers: Value) -> Vec<(String, bool)> {
    write_mcp_json(root, servers);
    scan_protecting(root, protected)
        .candidates
        .into_iter()
        .map(|candidate| (candidate.name, candidate.inside_root))
        .collect()
}

#[test]
fn a_relative_protected_root_is_resolved_against_the_daemon_cwd_8390() {
    let temp = TempDir::new().unwrap();
    let relative = PathBuf::from("docs");
    let inside = std::env::current_dir()
        .unwrap()
        .join(&relative)
        .join("handler");
    let found = marked(
        temp.path(),
        &[relative],
        json!({
            "external": {"command": "/usr/bin/docs"},
            "inside": {"command": inside.to_string_lossy()},
        }),
    );
    assert_eq!(
        found,
        vec![("external".into(), false), ("inside".into(), true)]
    );
}

#[test]
fn a_root_missing_behind_an_alias_is_found_by_its_real_spelling_8338() {
    let temp = TempDir::new().unwrap();
    let actual = temp.path().join("actual");
    fs::create_dir_all(&actual).unwrap();
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&actual, &alias).unwrap();
    let scanned = temp.path().join("scanned");
    fs::create_dir_all(&scanned).unwrap();
    let handler = actual.join("team/handler");
    let aliased = alias.join("team/handler");
    let found = marked(
        &scanned,
        &[PathBuf::new(), alias.join("team")],
        json!({
            "real": {"command": "/usr/bin/docs", "args": [handler.to_string_lossy()]},
            "alias": {"command": "/usr/bin/docs", "args": [aliased.to_string_lossy()]},
            "other": {"command": "/usr/bin/docs", "args": [actual.join("teammate").to_string_lossy()]},
            "external": {"command": "/usr/bin/docs"},
        }),
    );
    assert_eq!(
        found,
        vec![
            ("alias".into(), true),
            ("external".into(), false),
            ("other".into(), false),
            ("real".into(), true),
        ]
    );
}

#[test]
fn a_root_that_cannot_be_resolved_is_kept_as_written_8338() {
    let temp = TempDir::new().unwrap();
    let broken = temp.path().join("broken");
    std::os::unix::fs::symlink(temp.path().join("nowhere"), &broken).unwrap();
    let root = broken.join("team");
    let scanned = temp.path().join("scanned");
    fs::create_dir_all(&scanned).unwrap();
    let found = marked(
        &scanned,
        &[root.clone()],
        json!({
            "inside": {"command": "/usr/bin/docs", "args": [root.join("handler").to_string_lossy()]},
            "external": {"command": "/usr/bin/docs"},
        }),
    );
    assert_eq!(
        found,
        vec![("external".into(), false), ("inside".into(), true)]
    );
}

#[test]
fn a_root_spelled_in_another_letter_case_is_the_same_place_8338() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("TeamRoot");
    fs::create_dir_all(&root).unwrap();
    let swapped = temp.path().join("teamroot");
    let same_place = match (file_identity(&root), file_identity(&swapped)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };
    let scanned = temp.path().join("scanned");
    fs::create_dir_all(&scanned).unwrap();
    let found = marked(
        &scanned,
        &[root],
        json!({
            "swapped": {"command": "/usr/bin/docs", "args": [swapped.join("x").to_string_lossy()]},
            "external": {"command": "/usr/bin/docs"},
        }),
    );
    let swapped_is_inside = found
        .iter()
        .any(|(name, inside)| name == "swapped" && *inside);
    assert_eq!(swapped_is_inside, same_place);
    assert!(found.contains(&("external".into(), false)));
}

#[cfg(unix)]
fn codex_declaration_root(temp: &Path) -> (PathBuf, PathBuf) {
    let outside = temp.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("config.toml"),
        "[mcp_servers.outside]\ncommand = \"/usr/bin/outside\"\n",
    )
    .unwrap();
    let root = temp.join("root");
    fs::create_dir_all(root.join(".codex")).unwrap();
    fs::write(
        root.join(".codex/config.toml"),
        "[mcp_servers.inside]\ncommand = \"/usr/bin/inside\"\n",
    )
    .unwrap();
    (root, outside)
}

#[cfg(unix)]
fn read_between(root: &Path, between: &mut dyn FnMut(usize)) -> Parsed<Option<String>> {
    use std::io::Read as _;
    let mut file = open_declaration_file_between(root, ProjectMcpSource::CodexConfig, between)?
        .expect("declaration exists");
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    Ok(Some(text))
}

#[cfg(unix)]
#[test]
fn a_parent_replaced_by_a_link_before_it_is_opened_is_refused_8337() {
    let temp = TempDir::new().unwrap();
    let (root, outside) = codex_declaration_root(temp.path());
    let mut swap = |opened: usize| {
        if opened == 0 {
            fs::rename(root.join(".codex"), root.join(".codex-real")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join(".codex")).unwrap();
        }
    };
    assert_eq!(
        read_between(&root, &mut swap),
        Err("is reached through a link")
    );
}

#[cfg(unix)]
#[test]
fn a_parent_replaced_after_it_is_pinned_cannot_redirect_the_read_8337() {
    let temp = TempDir::new().unwrap();
    let (root, outside) = codex_declaration_root(temp.path());
    let mut swap = |opened: usize| {
        if opened == 1 {
            fs::rename(root.join(".codex"), root.join(".codex-real")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join(".codex")).unwrap();
        }
    };
    let text = read_between(&root, &mut swap).unwrap().unwrap();
    assert!(text.contains("inside"), "{text}");
    assert!(!text.contains("outside"), "{text}");
}

#[cfg(unix)]
#[test]
fn a_leaf_replaced_by_a_link_before_it_is_opened_is_refused_8337() {
    let temp = TempDir::new().unwrap();
    let (root, outside) = codex_declaration_root(temp.path());
    let mut swap = |opened: usize| {
        if opened == 1 {
            fs::remove_file(root.join(".codex/config.toml")).unwrap();
            std::os::unix::fs::symlink(
                outside.join("config.toml"),
                root.join(".codex/config.toml"),
            )
            .unwrap();
        }
    };
    assert_eq!(read_between(&root, &mut swap), Err("is a link"));
}

#[cfg(unix)]
#[test]
fn a_declaration_that_is_a_fifo_in_a_directory_is_refused_without_waiting_8337() {
    let temp = TempDir::new().unwrap();
    fs::create_dir_all(temp.path().join(".codex")).unwrap();
    nix::unistd::mkfifo(
        &temp.path().join(".codex/config.toml"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
    let scan = scan_root(temp.path());
    assert!(scan.candidates.is_empty());
    assert_eq!(
        scan.problems,
        vec![".codex/config.toml is not a regular file"]
    );
}

#[cfg(unix)]
#[test]
fn a_declaration_larger_than_the_bound_is_refused_through_a_directory_8337() {
    let temp = TempDir::new().unwrap();
    fs::create_dir_all(temp.path().join(".codex")).unwrap();
    fs::write(
        temp.path().join(".codex/config.toml"),
        vec![b'#'; MAX_PROJECT_MCP_FILE_BYTES as usize + 1],
    )
    .unwrap();
    let scan = scan_root(temp.path());
    assert_eq!(
        scan.problems,
        vec![".codex/config.toml is larger than 256 KiB"]
    );
}
