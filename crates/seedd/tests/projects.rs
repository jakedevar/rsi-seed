//! #9528: operator project calls through the built daemon and its fenced stand-in.
#[cfg(target_os = "linux")]
#[path = "projects/store.rs"]
mod store;
mod support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::{Duration, Instant};

use rsi_common::identity::old_harness;
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{
    ConversationEvent, Project, SandboxKind, Session, SessionProvider, SessionStatus,
};
use serde_json::{Value, json};
use support::{Client, FENCED_CLAUDE, Instance, disk_scratch, git, repository};
use uuid::Uuid;

fn create(client: &mut Client, name: &str, path: &Path) -> Project {
    client.read(
        "CreateProject",
        json!({
            "name": name, "path": path, "description": "test project", "color": null
        }),
    )
}

fn launch(project: Option<Uuid>, dir: Option<&Path>, query: &str) -> Value {
    json!({
        "project_id": project, "working_dir": dir, "query": query,
        "provider": SessionProvider::Claude, "model": "fake-model", "tags": ["seed-test"]
    })
}

fn refused(client: &mut Client, method: &str, params: Value, code: &str) {
    let error = client.call(method, params).expect_err("expected refusal");
    assert_eq!(error.code, INVALID_PARAMS, "{method}: {error:?}");
    assert_eq!(
        error.data.as_ref().map(|d| &d["code"]),
        Some(&json!(code)),
        "{method}: {error:?}"
    );
}

#[test]
fn project_admission() {
    if support::skip_if_already_seatbelt_confined("project_admission") {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path();
    let mut daemon = Instance::start(base, "one");
    daemon.install_provider(FENCED_CLAUDE);
    let mut client = daemon.client();
    let good = repository(&base.join("good"));
    let alias = base.join("alias");
    symlink(&good, &alias).unwrap();
    let project = create(&mut client, "initial", &alias);
    assert_eq!(project.path.as_deref(), Some(good.as_path()));
    assert_eq!(project.color, Project::DEFAULT_COLOR);
    let id = project.id;
    let saved: Project = client.read(
        "UpdateProject",
        json!({
            "id": id, "name": "saved", "path": null, "description": null, "color": "#445566"
        }),
    );
    assert_eq!(saved.id, id);
    assert_eq!(saved.name, "saved");
    assert_eq!(saved.color, "#445566");
    assert_eq!(saved.path, project.path);
    assert_eq!(saved.description, project.description);
    assert_eq!(saved.created_at, project.created_at);
    assert_eq!(git(&good, &["for-each-ref", "refs/seed"]), "");

    // All decoys live in the private fixture. Names come from the identity module.
    let home = daemon.user_home.join(old_harness::HOME_DIR_NAME);
    let checkout = repository(&daemon.user_home.join(old_harness::REPOSITORY_DIR_NAME));
    let foreign = repository(&home.join(old_harness::SANDBOXES_DIR_NAME).join("foreign"));
    let link = base.join("link");
    symlink(&foreign, &link).unwrap();
    let outward = home.join("outward");
    symlink(&good, &outward).unwrap();
    let linked = base.join("linked");
    git(
        &foreign,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            "HEAD",
        ],
    );
    let gitfile = base.join("gitfile");
    fs::create_dir(&gitfile).unwrap();
    let pointer = format!("gitdir: {}/.git\n", foreign.display());
    fs::write(gitfile.join(".git"), &pointer).unwrap();
    let foreign_refs = git(&foreign, &["for-each-ref"]);
    let malformed = repository(&base.join("malformed"));
    fs::write(malformed.join(".git/config.worktree"), "").unwrap();
    let old = "working_dir_is_old_harness_property";
    for (dir, code) in [
        (&checkout, old),
        (&home, old),
        (&foreign, old),
        (&link, old),
        (&outward, old),
        (&linked, old),
        (&gitfile, old),
        (&malformed, "repository_shape_refused"),
    ] {
        refused(
            &mut client,
            "CreateProject",
            json!({"name": "bad", "path": dir}),
            code,
        );
        refused(
            &mut client,
            "UpdateProject",
            json!({"id": id, "name": "bad", "path": dir}),
            code,
        );
        refused(
            &mut client,
            "LaunchSession",
            launch(None, Some(dir), "bad"),
            code,
        );
    }
    refused(
        &mut client,
        "CreateProject",
        json!({"name":"plain", "path":daemon.work}),
        "worker_fs_isolation_unsupported",
    );
    let unborn = base.join("unborn");
    fs::create_dir(&unborn).unwrap();
    git(&unborn, &["init", "-q"]);
    refused(
        &mut client,
        "CreateProject",
        json!({"name":"empty", "path":unborn}),
        "sandbox_allocation_failed",
    );

    // A previously good registration cannot vouch for today's gitfile. Even
    // an unrelated valid working_dir must not let a project launch through.
    let other = repository(&base.join("other"));
    let unknown = client
        .call(
            "LaunchSession",
            launch(Some(Uuid::nil()), Some(&other), "unknown"),
        )
        .unwrap_err();
    assert_eq!(unknown.code, INVALID_PARAMS);
    assert!(unknown.message.contains("project not found"));
    refused(
        &mut client,
        "LaunchSession",
        launch(Some(id), Some(&other), "wrong"),
        "project_repository_mismatch",
    );
    fs::rename(good.join(".git"), base.join("prior")).unwrap();
    fs::write(good.join(".git"), pointer).unwrap();
    for dir in [None, Some(good.as_path()), Some(other.as_path())] {
        refused(
            &mut client,
            "LaunchSession",
            launch(Some(id), dir, "bad"),
            old,
        );
    }
    refused(
        &mut client,
        "UpdateProject",
        json!({"id": id, "color": "bad"}),
        old,
    );
    assert_eq!(
        client.read::<Value>("ListProjects", Value::Null),
        json!([saved])
    );
    assert_eq!(client.read::<Value>("ListSessions", Value::Null), json!([]));
    assert_eq!(
        fs::read_dir(daemon.home.join("sandboxes")).unwrap().count(),
        0
    );
    assert_eq!(git(&foreign, &["for-each-ref"]), foreign_refs);
    assert!(daemon.stop().success());
}

fn session(client: &mut Client, id: Uuid) -> Session {
    client.read("GetSession", json!({"session_id": id}))
}

fn wait_for(client: &mut Client, id: Uuid, status: SessionStatus) -> Session {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let row = session(client, id);
        if row.status == status {
            return row;
        }
        assert!(
            row.status != SessionStatus::Failed && Instant::now() < deadline,
            "waiting for {status:?}, got {row:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[derive(serde::Deserialize)]
struct LaunchSessionResult {
    session_id: Uuid,
}

#[test]
fn project_launch() {
    if support::skip_if_already_seatbelt_confined("project_launch") {
        return;
    }
    let scratch = disk_scratch();
    let mut daemon = Instance::start(scratch.path(), "one");
    daemon.install_provider(FENCED_CLAUDE);
    let first = repository(&daemon.root.join("first"));
    let second = repository(&daemon.root.join("second"));
    fs::write(first.join("project-only"), "from first").unwrap();
    git(&first, &["add", "project-only"]);
    git(&first, &["commit", "-q", "-m", "project head"]);
    let head = git(&first, &["rev-parse", "HEAD"]);
    let donor_refs = git(&first, &["for-each-ref"]);
    fs::write(
        daemon.bin.join("probes"),
        format!("write {}/README.md\n", first.display()),
    )
    .unwrap();
    let mut client = daemon.client();
    let project = create(&mut client, "one", &first);
    let launch_result: LaunchSessionResult = client.read(
        "LaunchSession",
        launch(Some(project.id), None, "project FAKE_CLAUDE_HOLD"),
    );
    let id = launch_result.session_id;
    let running = wait_for(&mut client, id, SessionStatus::Running);
    assert_eq!(running.project_id, Some(project.id));
    assert_eq!(running.working_dir, first);
    assert_eq!(running.sandbox_kind, Some(SandboxKind::GitWorktree));
    let root = daemon.home.join("sandboxes").join(id.to_string());
    assert_eq!(running.sandbox_root.as_ref(), Some(&root));
    let health: Value = client.read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    assert_eq!(health["worker_fs_isolation_sessions"]["fenced"], 1);
    fs::write(daemon.bin.join("release"), "").unwrap();
    wait_for(&mut client, id, SessionStatus::Completed);
    let events: Vec<ConversationEvent> = client.read("GetConversation", json!({"session_id":id}));
    let lines: Vec<_> = events.iter().map(|event| event.content.as_str()).collect();
    assert!(
        lines.contains(&format!("FACT cwd={}", root.display()).as_str()),
        "{lines:?}"
    );
    assert!(lines.contains(&"FACT git_head=project head"), "{lines:?}");
    let denied = format!("PROBE write {}/README.md => DENIED", first.display());
    assert!(
        lines.iter().any(|line| line.starts_with(&denied)),
        "{lines:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("project-only")).unwrap(),
        "from first"
    );
    // The stand-in made one commit in the private snapshot. Its parent
    // must be the exact project tip, with no pin or other donor ref change.
    assert_eq!(git(&root, &["rev-parse", "HEAD^"]), head);
    assert_eq!(git(&root, &["rev-parse", "refs/remotes/origin/main"]), head);
    assert_eq!(git(&first, &["for-each-ref"]), donor_refs);
    assert_eq!(
        fs::read_to_string(root.join(".git/seed-source")).unwrap(),
        format!("store-v1\n{}", first.join(".git/objects").display())
    );
    let key =
        rsid_store::sandbox::git_worktree::private_layout::object_store::key(&first.join(".git"))
            .unwrap();
    let objects = daemon
        .home
        .join("object-stores")
        .join(key)
        .join("repo/objects");
    let alternate = root.join(".git/objects/info/alternates");
    assert!(fs::symlink_metadata(&alternate).unwrap().is_file());
    assert_eq!(
        fs::read_to_string(&alternate).unwrap(),
        format!("{}\n", objects.display())
    );
    assert!(
        !objects.join("info/alternates").exists(),
        "store borrows from another repository"
    );
    assert!(root.join("stand-in-wrote-this.txt").exists());
    assert!(!first.join("stand-in-wrote-this.txt").exists());

    // The project now points elsewhere. A continuation stays on the
    // session's original custody root, and a fresh launch uses the new one.
    let updated: Project = client.read("UpdateProject", json!({"id": project.id, "path": second}));
    assert_eq!(updated.path.as_ref(), Some(&second));
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": id, "query": "continue here", "idempotency_key": "continued"
            }),
        )
        .unwrap();
    let continued = wait_for(&mut client, id, SessionStatus::Completed);
    assert_eq!(continued.working_dir, first);
    assert_eq!(continued.sandbox_root.as_ref(), Some(&root));
    let events: Vec<ConversationEvent> = client.read("GetConversation", json!({"session_id": id}));
    let cwd = format!("FACT cwd={}", root.display());
    assert_eq!(
        events.iter().filter(|event| event.content == cwd).count(),
        2
    );
    let subdir = second.join("subdir");
    fs::create_dir(&subdir).unwrap();
    let fresh: LaunchSessionResult = client.read(
        "LaunchSession",
        launch(Some(project.id), Some(&subdir), "new"),
    );
    let new = wait_for(&mut client, fresh.session_id, SessionStatus::Completed);
    assert_eq!(new.project_id, Some(project.id));
    assert_eq!(new.working_dir, second);
    assert!(!new.sandbox_root.unwrap().join("project-only").exists());
    assert!(daemon.stop().success());
}

#[test]
fn project_delete() {
    if support::skip_if_already_seatbelt_confined("project_delete") {
        return;
    }
    let scratch = disk_scratch();
    let mut daemon = Instance::start(scratch.path(), "one");
    daemon.install_provider(FENCED_CLAUDE);
    let repo = repository(&daemon.root.join("repo"));
    let mut client = daemon.client();
    let project = create(&mut client, "repo", &repo);
    let retained: Project = client.read("CreateProject", json!({"name":"unscoped","path":null}));
    // A write error from the store must reach the caller. In particular the
    // project form must not see a successful rename to an occupied name.
    client
        .call(
            "UpdateProject",
            json!({"id":project.id,"name":retained.name}),
        )
        .expect_err("unique project names");
    assert_eq!(
        client.read::<Value>("ListProjects", Value::Null),
        json!([project, retained])
    );
    refused(
        &mut client,
        "LaunchSession",
        launch(Some(retained.id), None, "no directory"),
        "working_dir_required",
    );
    let error = client
        .call("DeleteProject", json!({"id": Project::HOME_ID}))
        .unwrap_err();
    assert_eq!(error.code, INVALID_PARAMS);
    assert!(error.message.contains(Project::HOME_DELETE_REFUSED));
    // A directory-only launch finds the registered project. Deleting it
    // while the turn is running must not touch the worktree or its process.
    let LaunchSessionResult { session_id: id } = client.read(
        "LaunchSession",
        launch(None, Some(&repo), "FAKE_CLAUDE_HOLD"),
    );
    let running = wait_for(&mut client, id, SessionStatus::Running);
    assert_eq!(running.project_id, Some(project.id));
    let root = running.sandbox_root.as_deref().unwrap();
    fs::write(root.join("keep"), "in sandbox").unwrap();
    fs::write(repo.join("keep"), "in project").unwrap();
    let refs = git(&repo, &["for-each-ref"]);
    for _ in 0..2 {
        let answer: Value = client.read("DeleteProject", json!({"id": project.id}));
        assert_eq!(answer, json!({"success":true}));
    }
    let detached = session(&mut client, id);
    assert_eq!(detached.status, SessionStatus::Running);
    assert_eq!(detached.project_id, None);
    assert_eq!(detached.sandbox_root, running.sandbox_root);
    assert_eq!(detached.sandbox_branch, running.sandbox_branch);
    assert_eq!(detached.working_dir, repo);
    assert_eq!(git(&repo, &["for-each-ref"]), refs);
    assert_eq!(fs::read_to_string(root.join("keep")).unwrap(), "in sandbox");
    assert_eq!(fs::read_to_string(repo.join("keep")).unwrap(), "in project");
    fs::write(daemon.bin.join("release"), "").unwrap();
    assert!(
        wait_for(&mut client, id, SessionStatus::Completed)
            .project_id
            .is_none()
    );
    assert_eq!(
        client.read::<Value>("ListProjects", Value::Null),
        json!([retained])
    );
    assert!(daemon.stop().success());
}

#[test]
fn project_assignment_and_prefix() {
    if support::skip_if_already_seatbelt_confined("project_assignment_and_prefix") {
        return;
    }
    use rsi_common::session_refs::ResolveSessionIdPrefixResultV1;

    let scratch = disk_scratch();
    let mut daemon = Instance::start(scratch.path(), "one");
    daemon.install_provider(FENCED_CLAUDE);
    let mut client = daemon.client();
    let one = create(&mut client, "one", &repository(&daemon.root.join("one")));
    let two = create(&mut client, "two", &repository(&daemon.root.join("two")));
    let LaunchSessionResult { session_id: id } =
        client.read("LaunchSession", launch(Some(one.id), None, "one"));
    let before = wait_for(&mut client, id, SessionStatus::Completed);

    let prefix = id.to_string()[..13].to_uppercase();
    let found: ResolveSessionIdPrefixResultV1 =
        client.read("ResolveSessionIdPrefix", json!({"id_prefix": prefix}));
    assert_eq!(found.session_ids, [id]);
    assert!(!found.truncated);
    let missing: ResolveSessionIdPrefixResultV1 = client.read(
        "ResolveSessionIdPrefix",
        json!({"id_prefix": "0000000000000000"}),
    );
    assert!(missing.session_ids.is_empty() && !missing.truncated);
    for bad in ["1234567", "not-hex!", &id.to_string()] {
        let error = client
            .call("ResolveSessionIdPrefix", json!({"id_prefix": bad}))
            .unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS);
        assert!(error.message.contains("session_id_prefix_invalid"));
    }

    for (sid, pid) in [(id, Uuid::nil()), (Uuid::nil(), two.id)] {
        let error = client
            .call(
                "UpdateSessionProject",
                json!({"session_id":sid,"project_id":pid}),
            )
            .unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS);
    }
    assert_eq!(session(&mut client, id).project_id, Some(one.id));
    for target in [Some(two.id), None] {
        let result: Value = client.read(
            "UpdateSessionProject",
            json!({"session_id":id,"project_id":target}),
        );
        assert_eq!(result, json!({"ok":true}));
        let after = session(&mut client, id);
        assert_eq!(after.project_id, target);
        assert_eq!(after.working_dir, before.working_dir);
        assert_eq!(after.sandbox_root, before.sandbox_root);
        assert_eq!(after.sandbox_branch, before.sandbox_branch);
        let filtered: Vec<Session> = client.read("ListSessions", json!({"project_id":two.id}));
        assert_eq!(filtered.first().map(|s| s.id), target.map(|_| id));
    }
    assert!(daemon.stop().success());
}
