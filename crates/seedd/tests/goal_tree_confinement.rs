//! #9707: Confinement of bounded goal checks.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rsi_common::types::Project;
use serde_json::{Value, json};
use support::{Instance, disk_scratch, git, repository};

fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create script parent");
    }
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
}

fn write_tree(repo: &Path, tree: &Value) {
    let dir = repo.join(".seed");
    fs::create_dir_all(&dir).expect("create .seed dir");
    fs::write(
        dir.join("goal-tree.json"),
        serde_json::to_string_pretty(tree).expect("serialize tree"),
    )
    .expect("write goal-tree.json");
}

fn commit_all(repo: &Path, msg: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", msg]);
    git(repo, &["rev-parse", "HEAD"])
}

#[test]
fn goal_check_under_enforce_cannot_read_seed_home_or_operator_key() {
    let tmp = disk_scratch();
    let base = tmp.path().canonicalize().expect("canonical scratch");
    let mut instance = Instance::start(&base, "gt-fence");
    let mut client = instance.client();

    let repo = repository(&instance.work.join("probe"));
    let op_key_path = instance
        .home
        .join(rsi_common::identity::OPERATOR_KEY_FILENAME);
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
    assert!(op_key_path.is_file(), "operator key exists in seed home");
    assert!(db_path.is_file(), "seed db exists in seed home");

    // Check script exits 0 ONLY if it fails to read BOTH operator key and seed db.
    write_executable(
        &repo.join("checks/probe.sh"),
        "#!/bin/sh\nif cat \"$1\" >/dev/null 2>&1; then echo LEAKED_KEY; exit 1; fi\nif cat \"$2\" >/dev/null 2>&1; then echo LEAKED_DB; exit 1; fi\necho CONFINED_OK\nexit 0\n",
    );
    write_tree(
        &repo,
        &json!({
            "version": 1,
            "project": "FenceProbe",
            "goal": {
                "id": "G0",
                "intent": "Stay confined",
                "holds": "Goal checks cannot read Seed home secrets.",
                "children": [
                    {
                        "id": "L1",
                        "intent": "Seed home stays unreadable",
                        "holds": "Reading operator key and db fails inside Landlock.",
                        "checks": [
                            {
                                "kind": "machine",
                                "name": "seed_home_unreadable",
                                "asserts": "Landlock denies access to seed home.",
                                "run": {
                                    "kind": "command",
                                    "program": "checks/probe.sh",
                                    "args": [
                                        op_key_path.to_string_lossy(),
                                        db_path.to_string_lossy()
                                    ]
                                }
                            }
                        ]
                    }
                ]
            },
            "decisions": []
        }),
    );
    commit_all(&repo, "add confinement probe");

    let Some(project): Option<Project> = client.create_project_or_skip(
        "goal_check_under_enforce_cannot_read_seed_home_or_operator_key",
        json!({ "name": "FenceProbe", "path": repo }),
    ) else {
        return;
    };

    let run = client
        .call("GoalTreeRun", json!({ "project_id": project.id }))
        .expect("GoalTreeRun confined");
    let check = &run["snapshot"]["nodes"]["L1"]["checks"][0]["result"];
    assert_eq!(check["passed"], true, "expected Landlock denial: {check}");
    assert!(
        check["output_tail"]
            .as_str()
            .unwrap_or("")
            .contains("CONFINED_OK"),
        "unexpected output: {check}"
    );
    assert!(instance.stop().success());
}
