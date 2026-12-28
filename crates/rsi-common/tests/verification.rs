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
    #[serde(default)]
    name: String,
    package: String,
    kind: String,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    filters: Vec<String>,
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
            } else if target.kind.iter().any(|k| {
                matches!(
                    k.as_str(),
                    "lib" | "rlib" | "dylib" | "staticlib" | "cdylib" | "proc-macro"
                )
            }) {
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
        "[workspace]\n[package]\nname='demo'\nversion='0.1.0'\nedition='2024'\n[lib]\ntest=false\n",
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
        if step["kind"] == "lib" {
            // Targets with test = false need --lib on Cargo's side of the separator.
            let cargo_args = args.split(|arg| *arg == "--").next().unwrap();
            assert!(cargo_args.contains(&"--lib"), "{step}");
        }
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

#[test]
fn the_short_tier_is_the_one_list_of_landing_checks() {
    use serde_json::Value;

    let root = Path::new(rsi_common::manifest_dir!()).join("../..");
    if !root.join("crates/seedd").exists() {
        return;
    }
    let output = Command::new("scripts/seed/verify.sh")
        .current_dir(&root)
        .args(["--list", "--tier", "short"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let commands: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let step: Value = serde_json::from_str(line).unwrap();
            let argv: Vec<&str> = step["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap())
                .collect();
            argv.join(" ")
        })
        .collect();
    assert_eq!(
        commands,
        [
            "cargo check --locked --workspace --all-targets",
            "cargo test --locked -p rsi-common --no-fail-fast --test verification",
            "cargo test --locked -p rsi --lib -- key_tables::",
            "cargo test --locked -p rsi-tui-base --lib -- client::reconnect_tests::",
            "cargo test --locked -p seedd --no-fail-fast --test run_session_cli --test smoke_session --test policy_failures",
            "cargo test --locked -p rsid-store --lib -- store::model_control:: store::cold_archive::read_",
        ]
    );
    let profile = fs::read_to_string(root.join(".rsi/project.toml")).unwrap_or_default();
    assert!(
        !profile.contains("[recipes") && !profile.contains("\nverification"),
        "the landing checks are declared in scripts/seed/verify.json only"
    );
}

#[test]
fn every_direct_caller_is_a_declared_dependent() {
    use serde_json::Value;
    use std::collections::BTreeSet;

    let root = Path::new(rsi_common::manifest_dir!()).join("../..");
    if !root.join("crates/seedd").exists() {
        return;
    }
    let data = fs::read(root.join("scripts/seed/verify.json")).unwrap();
    let plan: Value = serde_json::from_slice(&data).unwrap();
    let declared = plan["land"]["dependents"]
        .as_object()
        .expect("land.dependents");
    let output = Command::new("cargo")
        .current_dir(&root)
        .args(["metadata", "--offline", "--no-deps", "--format-version=1"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let metadata: Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = metadata["packages"].as_array().unwrap();
    let names: BTreeSet<&str> = packages
        .iter()
        .map(|package| package["name"].as_str().unwrap())
        .collect();
    let lists = |package: &str, dependent: &str| {
        declared
            .get(package)
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|name| name == dependent))
    };
    let mut missing = Vec::new();
    for package in packages {
        let caller = package["name"].as_str().unwrap();
        for dependency in package["dependencies"].as_array().unwrap() {
            let name = dependency["name"].as_str().unwrap();
            let normal = dependency["kind"].is_null();
            if normal && names.contains(name) && !lists(name, caller) {
                missing.push(format!("{name} -> {caller}"));
            }
        }
    }
    assert!(missing.is_empty(), "add to land.dependents: {missing:?}");
    for (package, dependents) in declared {
        assert!(names.contains(package.as_str()), "{package}");
        for dependent in dependents.as_array().unwrap() {
            assert!(names.contains(dependent.as_str().unwrap()), "{dependent}");
        }
    }
}

fn is_test_attribute(code: &str) -> bool {
    code.strip_prefix("#[")
        .and_then(|rest| rest.split(['(', ']']).next())
        .is_some_and(|path| path == "test" || path.ends_with("::test"))
}

fn without_qualifiers(code: &str) -> &str {
    let item = match code.strip_prefix("pub(") {
        Some(rest) => rest.split_once(") ").map_or(code, |(_, item)| item),
        None => code.strip_prefix("pub ").unwrap_or(code),
    };
    item.strip_prefix("async ").unwrap_or(item)
}

/// Adds the test names in `file`, as libtest prints them, without building.
/// It follows `mod`, `#[path]` and `include!` lines and relies on rustfmt
/// layout: an inline module closes with a `}` at its `mod` line's indent.
fn scan(file: &Path, children: &Path, module: &str, names: &mut Vec<String>) {
    let text = fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let here = file.parent().unwrap();
    let mut inline: Vec<(usize, &str)> = Vec::new();
    let (mut path, mut test) = (None, false);
    for line in text.lines() {
        let code = line.trim_start();
        let indent = line.len() - code.len();
        if let Some(rest) = code.strip_prefix("#[path = \"") {
            path = rest.split('"').next();
            continue;
        }
        if is_test_attribute(code) {
            test = true;
            continue;
        }
        let mut prefix = module.to_owned();
        let mut dir = children.to_owned();
        for (_, name) in &inline {
            prefix = format!("{prefix}{name}::");
            dir.push(name);
        }
        let item = without_qualifiers(code);
        if let Some(rest) = code.strip_prefix("include!(\"") {
            let included = here.join(rest.split('"').next().unwrap());
            scan(&included, &dir, &prefix, names);
        } else if let Some(rest) = item.strip_prefix("mod ") {
            if let Some((name, _)) = rest.split_once(';') {
                let below = dir.join(name);
                let (child, below) = match path.take() {
                    Some(path) => {
                        let base = if inline.is_empty() { here } else { &dir };
                        let child = base.join(path);
                        let below = child.parent().unwrap().to_owned();
                        (child, below)
                    }
                    None => {
                        let flat = dir.join(format!("{name}.rs"));
                        if flat.exists() {
                            (flat, below)
                        } else {
                            (below.join("mod.rs"), below)
                        }
                    }
                };
                scan(&child, &below, &format!("{prefix}{name}::"), names);
            } else if let Some((name, tail)) = rest.split_once(" {")
                && !tail.contains('}')
            {
                inline.push((indent, name));
            }
        } else if code == "}" && inline.last().is_some_and(|(open, _)| *open == indent) {
            inline.pop();
        } else if test && let Some(rest) = item.strip_prefix("fn ") {
            let name = rest.split(['(', '<']).next().unwrap();
            names.push(format!("{prefix}{name}"));
            test = false;
        }
    }
}

/// The number of test attributes in every Rust file under `dir`.
fn test_attributes(dir: &Path) -> usize {
    let mut count = 0;
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            count += test_attributes(&path);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let text = fs::read_to_string(&path).unwrap();
            count += text
                .lines()
                .filter(|line| is_test_attribute(line.trim_start()))
                .count();
        }
    }
    count
}

/// The names that are not selected by exactly one library step of `package`,
/// each with the steps that select it. A filter matches as libtest does.
fn miscovered(names: &[String], plan: &Plan, package: &str) -> Vec<String> {
    let steps: Vec<_> = plan
        .steps
        .iter()
        .filter(|step| step.package == package && step.kind == "lib")
        .collect();
    names
        .iter()
        .filter_map(|test| {
            let selected: Vec<_> = steps
                .iter()
                .filter(|step| {
                    step.filters.is_empty()
                        || step.filters.iter().any(|f| test.contains(f.as_str()))
                })
                .map(|step| step.name.as_str())
                .collect();
            (selected.len() != 1).then(|| format!("{test} {selected:?}"))
        })
        .collect()
}

#[test]
fn each_store_library_test_is_in_exactly_one_step() {
    let root = Path::new(rsi_common::manifest_dir!()).join("../..");
    if !root.join("crates/seedd").exists() {
        return;
    }
    let data = fs::read(root.join("scripts/seed/verify.json")).unwrap();
    let plan: Plan = serde_json::from_slice(&data).unwrap();
    let src = root.join("crates/rsid-store/src");
    let mut names = Vec::new();
    scan(&src.join("lib.rs"), &src, "", &mut names);
    assert!(!names.is_empty());
    assert_eq!(
        names.len(),
        test_attributes(&src),
        "the walk from lib.rs missed a module that has tests"
    );
    let wrong = miscovered(&names, &plan, "rsid-store");
    assert!(
        wrong.is_empty(),
        "{} of {} tests are not in exactly one step, first: {:#?}",
        wrong.len(),
        names.len(),
        &wrong[..wrong.len().min(20)]
    );
}

#[test]
fn a_test_in_no_step_or_in_two_is_reported() {
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path();
    fs::write(
        src.join("lib.rs"),
        "pub(crate) mod a;\nmod b {\n    #[test]\n    fn two() {}\n}\n",
    )
    .unwrap();
    fs::write(
        src.join("a.rs"),
        "#[cfg(test)]\nmod tests {\n    #[tokio::test]\n    async fn one() {}\n}\n",
    )
    .unwrap();
    let mut names = Vec::new();
    scan(&src.join("lib.rs"), src, "", &mut names);
    assert_eq!(names, ["a::tests::one", "b::two"]);
    assert_eq!(test_attributes(src), 2);
    let plan: Plan = serde_json::from_str(
        r#"{"steps": [
            {"name":"x", "package":"demo", "kind":"lib", "filters":["a::"]},
            {"name":"y", "package":"demo", "kind":"lib", "filters":["a::tests", "c::"]}
        ], "excluded": []}"#,
    )
    .unwrap();
    assert_eq!(
        miscovered(&names, &plan, "demo"),
        [r#"a::tests::one ["x", "y"]"#, "b::two []"]
    );
}
