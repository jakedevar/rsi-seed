//! Keep the Seed verification list in sync with Cargo's discovered targets.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde::Deserialize;

#[derive(Deserialize)]
struct Plan {
    steps: Vec<Suite>,
    excluded: Vec<Exclusion>,
}

#[derive(Deserialize)]
struct Suite {
    package: String,
    kind: String,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Deserialize)]
struct Exclusion {
    #[serde(flatten)]
    suite: Suite,
    issue: u64,
    reason: String,
}

#[derive(Deserialize)]
struct Workspace {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    test: bool,
    #[serde(default, rename = "required-features")]
    features: Vec<String>,
}

fn unlisted(root: &Path, plan: &Plan) -> Vec<String> {
    let output = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--offline", "--no-deps", "--format-version=1"])
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let workspace: Workspace = serde_json::from_slice(&output.stdout).unwrap();
    let mut missing = Vec::new();
    for package in workspace.packages {
        for target in package.targets {
            let kind = if target.kind.iter().any(|k| k == "test") {
                "test"
            } else if target.test
                && target.kind.iter().any(|k| {
                    matches!(
                        k.as_str(),
                        "lib" | "rlib" | "dylib" | "staticlib" | "cdylib" | "proc-macro"
                    )
                })
            {
                "lib"
            } else {
                continue;
            };
            let matches = |suite: &Suite| {
                suite.package == package.name
                    && (suite.kind == kind || (kind == "test" && suite.kind == "export"))
                    && (kind == "lib" || suite.targets.contains(&target.name))
            };
            let listed = plan.steps.iter().any(|step| {
                matches(step) && target.features.iter().all(|f| step.features.contains(f))
            });
            let excluded = plan.excluded.iter().any(|entry| {
                matches(&entry.suite) && entry.issue > 0 && !entry.reason.trim().is_empty()
            });
            if !listed && !excluded {
                missing.push(format!("{} {kind} {}", package.name, target.name));
            }
        }
    }
    missing
}

#[test]
fn verification_covers_workspace() {
    let root = Path::new(rsi_common::manifest_dir!()).join("../..");
    // The standalone protocol split (#9627) ships only two crates and no Seed scripts.
    if !root.join("crates/seedd").exists() {
        return;
    }
    let data =
        fs::read(root.join("scripts/seed/verify.json")).expect("read scripts/seed/verify.json");
    let plan: Plan = serde_json::from_slice(&data).unwrap();
    let missing = unlisted(&root, &plan);
    assert!(missing.is_empty(), "missing from verify.json: {missing:?}");
}

#[test]
fn adding_an_unlisted_target_breaks_coverage() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\n[package]\nname='demo'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "").unwrap();
    let mut plan: Plan = serde_json::from_str(
        r#"{
        "steps": [{"package":"demo", "kind":"lib"}],
        "excluded": []
    }"#,
    )
    .unwrap();
    assert!(unlisted(root, &plan).is_empty());

    fs::create_dir(root.join("tests")).unwrap();
    fs::write(root.join("tests/new.rs"), "").unwrap();
    assert_eq!(unlisted(root, &plan), ["demo test new"]);
    plan.excluded.push(
        serde_json::from_str(
            r#"{
        "package":"demo", "kind":"test", "targets":["new"], "issue":1, "reason":" "
    }"#,
        )
        .unwrap(),
    );
    assert_eq!(unlisted(root, &plan), ["demo test new"]);
    plan.excluded[0].reason = "Requires an external service".into();
    assert!(unlisted(root, &plan).is_empty());
    plan.steps.clear();
    assert_eq!(unlisted(root, &plan), ["demo lib demo"]);
}

#[test]
fn listed_commands_match_the_plan_and_collect_all_failures() {
    use serde_json::Value;
    use std::collections::BTreeSet;

    let root = Path::new(rsi_common::manifest_dir!()).join("../..");
    if !root.join("crates/seedd").exists() {
        return;
    }
    let script = "scripts/seed/verify.sh";
    for doc in ["README.md", "AGENTS.md"] {
        assert!(fs::read_to_string(root.join(doc)).unwrap().contains(script));
    }

    let data = fs::read(root.join("scripts/seed/verify.json")).unwrap();
    let plan: Value = serde_json::from_slice(&data).unwrap();
    let output = Command::new(script)
        .current_dir(&root)
        .arg("--list")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = String::from_utf8(output.stdout).unwrap();
    let mut names = BTreeSet::new();
    let mut commands = Vec::new();
    let mut stand_in_failures = Vec::new();
    let steps = plan["steps"].as_array().unwrap();
    assert_eq!(lines.lines().count(), steps.len());
    for (line, step) in lines.lines().zip(steps) {
        let mut listed: Value = serde_json::from_str(line).unwrap();
        let argv = listed.as_object_mut().unwrap().remove("argv").unwrap();
        assert_eq!(&listed, step);
        let args: Vec<_> = argv
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(args[0], "cargo");
        assert!(args.contains(&"--locked"));
        assert!(args.iter().all(|a| !Path::new(a).is_absolute()));
        if step["name"] == "helpers" {
            assert!(args.windows(2).any(|w| w == ["--bin", "seed-rpc"]));
            assert!(args.windows(2).any(|w| w == ["--bin", "seed-agent-mcp"]));
        }
        commands.push(args.join(" "));
        // The stand-in for Cargo below fails exactly these subcommands.
        if matches!(args[1], "build" | "check") {
            stand_in_failures.push(step["name"].as_str().unwrap());
        }
        if step["package"] == "seedd" {
            assert!(names.contains("helpers"));
            assert_eq!(step["requires"], serde_json::json!(["helpers"]));
        }
        assert!(names.insert(step["name"].as_str().unwrap()));
    }
    for required in ["workspace", "registry", "export"] {
        assert!(names.contains(required));
    }
    for entry in plan["known"].as_array().unwrap() {
        assert!(names.contains(entry["step"].as_str().unwrap()));
        assert!(entry["issue"].as_u64().unwrap() > 0);
        assert!(!entry["reason"].as_str().unwrap().trim().is_empty());
    }

    // Stand in for Cargo so this check exercises the runner without recursing.
    let run = Command::new("sh")
        .current_dir(&root)
        .args([
            "-c",
            r#"
        cargo() {
            (IFS=' '; echo "cargo $*")
            case "$1" in build|check) return 1 ;; esac
        }
        . "$0"
    "#,
            script,
        ])
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(1));
    let stdout = String::from_utf8(run.stdout).unwrap();
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("cargo "))
            .collect::<Vec<_>>(),
        commands
    );
    // Every failed step is reported, in list order, and no other step is.
    for required in ["helpers", "workspace"] {
        assert!(stand_in_failures.contains(&required));
    }
    let expected = stand_in_failures
        .iter()
        .fold(String::from("Failed steps:"), |text, name| {
            text + "\n  " + name
        });
    assert_eq!(String::from_utf8(run.stderr).unwrap().trim(), expected);
}
