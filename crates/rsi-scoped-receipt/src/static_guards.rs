//! Static candidate checks shared by the scoped runner and the lander.

pub const REQUIRED: &[&str] = &[
    "whitespace",
    "new_python",
    "thoughts_additions",
    "crate_size",
    "shard_gates",
    "released_migrations",
    "starter_pins",
    "settings_preflight",
    "desktop_preflight",
    "identity_assertions",
    "target_reclaim",
    "guard_regressions",
    "store_boundary",
    "daemon_test_seams",
    "duplicate_mounts",
    "example_tests",
    "test_env_writes",
    "test_host_dependencies",
    "scoped_tracing_capture",
    "personal_paths",
    "agents_md_size",
    "portable_shell",
    "test_runtime_inputs",
    "e2e_tui_surfaces",
    "tui_snapshot_surfaces",
    "module_test_floor",
    "theme_test_guards",
    "tui_local_clock",
    "manifest_dir_guard",
    "cfg_feature_declared",
    "seeder_references",
    "inventory_witnesses",
    "guidance_rotation_percentage",
    "review_policy_compiled_children",
    "comment_policy",
    "escaped_envelope_tags",
    "protected_dml_writers",
    "hub_ingest_choke_point",
    "markdown_links",
];

/// The gate that may run candidate code: `guard_regressions` runs the
/// candidate's own guard binary (#5338).
pub const RUNS_CANDIDATE: &str = "guard_regressions";
pub const COMMENT_SOURCES_ENV: &str = "SEED_COMMENT_POLICY_SOURCES";

/// [`REQUIRED`] in execution order: the gate that runs candidate code goes
/// last, so every other trusted gate has read the tree before any candidate
/// side effect the kernel fence cannot stop (chmod, #5441). The scoped runner
/// and the lander (#5398) both run the gates in this order.
pub fn execution_order() -> impl Iterator<Item = &'static &'static str> {
    REQUIRED
        .iter()
        .filter(|name| **name != RUNS_CANDIDATE)
        .chain(REQUIRED.iter().filter(|name| **name == RUNS_CANDIDATE))
}

/// The gate of a native `// guard-regressions: stdout` guard names the base and
/// head it judges, so a guard changed by the candidate can leave the base guard's
/// findings on the head tree to `guard_regressions` (#5309).
pub const CHANGED_GUARD_BASE: &str = "--changed-guard-base";
pub const CHANGED_GUARD_HEAD: &str = "--changed-guard-head";
/// The guard modules whose gate takes [`CHANGED_GUARD_BASE`] and
/// [`CHANGED_GUARD_HEAD`]: the gates that may defer to `guard_regressions`.
pub const CHANGED_GUARD_SOURCES: &[&str] = &[
    "crates/rsi-repo-guards/src/target_reclaim.rs",
    "crates/rsi-repo-guards/src/store_boundary.rs",
];

/// #5338: the daemon builds the candidate's own `seed-repo-guard` when a
/// trusted (rolling-tool) `scoped_test` judges a candidate that changes one of
/// [`CHANGED_GUARD_SOURCES`], and names it to the runner in this variable as
/// `SOURCE_COMMIT=PATH`. The runner passes it to `guard_regressions` as
/// [`CANDIDATE_BINARY`]. The binary is candidate code and is never trusted:
/// its findings on the head tree can only fail the gate.
pub const CANDIDATE_GUARD_ENV: &str = "SEED_SCOPED_TEST_CANDIDATE_GUARD";
/// `guard_regressions --candidate-binary SOURCE_COMMIT=PATH`.
pub const CANDIDATE_BINARY: &str = "--candidate-binary";
// #7782: a guard that could not read its input exits this; no gate may waive it as a base red.
pub const INCOMPLETE_AUDIT_EXIT: i32 = 3;

/// The arguments gate `name` adds for a daemon-built candidate guard
/// (`SOURCE_COMMIT=PATH`): [`CANDIDATE_BINARY`] for `guard_regressions`,
/// nothing for every other gate or without one. The scoped runner (#5338) and
/// the lander (#5398) both append it to [`command`]'s arguments.
pub fn candidate_args(name: &str, candidate: Option<&str>) -> Vec<String> {
    match candidate {
        Some(candidate) if name == RUNS_CANDIDATE && !candidate.is_empty() => {
            vec![CANDIDATE_BINARY.into(), candidate.into()]
        }
        _ => Vec::new(),
    }
}

/// A repo-guard subcommand, its arguments, and its timeout in seconds.
/// Both callers run it with the merged candidate as the working directory.
pub fn command(name: &str, base: &str, head: &str) -> Option<(&'static str, Vec<String>, u64)> {
    let pair = || vec![base.into(), head.into()];
    let root = || vec!["--root".into(), ".".into()];
    let changed_guard = || {
        vec![
            "--root".into(),
            ".".into(),
            CHANGED_GUARD_BASE.into(),
            base.into(),
            CHANGED_GUARD_HEAD.into(),
            head.into(),
        ]
    };
    let (command, args, timeout) = match name {
        "new_python" => ("new-python", pair(), 1800),
        "thoughts_additions" => ("thoughts-additions", pair(), 120),
        "crate_size" => ("crate-size", pair(), 1800),
        "shard_gates" => (
            "rsid-test-shards",
            vec![
                "--require-gates".into(),
                "--require-direct-gates".into(),
                "--root".into(),
                ".".into(),
            ],
            1800,
        ),
        "released_migrations" => ("released-migrations", pair(), 1800),
        "starter_pins" => ("starter-pins", pair(), 1800),
        "settings_preflight" => ("settings-preflight", pair(), 1800),
        "desktop_preflight" => ("desktop-preflight", pair(), 1800),
        "identity_assertions" => ("identity-assertions", vec![], 1800),
        "target_reclaim" => ("target-reclaim", changed_guard(), 1800),
        "guard_regressions" => (
            "guard-regressions",
            vec![base.into(), head.into(), "--repo".into(), ".".into()],
            900,
        ),
        "store_boundary" => ("store-boundary", changed_guard(), 1800),
        "daemon_test_seams" => ("daemon-test-seams", root(), 1800),
        "duplicate_mounts" => ("duplicate-mounts", root(), 1800),
        "example_tests" => ("example-tests", vec![head.into()], 120),
        "test_env_writes" => ("test-env-writes", vec![], 1800),
        "test_host_dependencies" => ("test-host-dependencies", pair(), 1800),
        "scoped_tracing_capture" => ("scoped-tracing-capture", root(), 1800),
        "personal_paths" => ("personal-paths", vec![], 1800),
        "agents_md_size" => ("agents-md-size", vec![], 1800),
        "portable_shell" => ("portable-shell", vec!["--base".into(), base.into()], 1800),
        "test_runtime_inputs" => ("test-runtime-inputs", pair(), 1800),
        "e2e_tui_surfaces" => ("e2e-tui-surfaces", root(), 120),
        // Lists crates/rsi/src and the rsi-tui-base overlay/ui trees, no compile: #6699.
        "tui_snapshot_surfaces" => ("tui-snapshot-surfaces", root(), 120),
        // Reads the changed crates' sources at `head` (no compile): #6642.
        "module_test_floor" => ("module-test-floor", pair(), 600),
        "guidance_rotation_percentage" => (
            "guidance-rotation-percentage",
            vec!["--diff".into(), base.into(), head.into()],
            120,
        ),
        "theme_test_guards" => (
            "theme-test-guards",
            vec!["--diff".into(), base.into(), head.into()],
            120,
        ),
        // Scans crates/rsi and crates/rsi-tui-base; the allowlist only shrinks (#971).
        "tui_local_clock" => (
            "tui-local-clock",
            vec![
                "--root".into(),
                ".".into(),
                "--base".into(),
                base.into(),
                "--head".into(),
                head.into(),
            ],
            600,
        ),
        // Reads every committed `.rs` under crates/ once, only when the test it replaces is selected: #1260.
        "manifest_dir_guard" => ("manifest-dir-guard", pair(), 600),
        // Reads the added `.rs` files and their crates' Cargo.toml at `head` (no compile): #6773.
        "cfg_feature_declared" => ("cfg-feature-declared", pair(), 600),
        // Reads the changed daemon-crate `.rs` files at `head` (no compile): #6957.
        "seeder_references" => (
            "seeder-references",
            vec!["--diff".into(), base.into(), head.into()],
            120,
        ),
        // Reads the committed crate sources once, when the diff changes a path under crates/ (no compile): hub #6642 part 2.
        "review_policy_compiled_children" => ("review-policy-compiled-children", pair(), 600),
        "escaped_envelope_tags" => (
            "escaped-envelope-tags",
            vec!["--diff".into(), base.into(), head.into()],
            120,
        ),
        // Reads tools/inventory-witnesses.json and its files when the diff touches one: #6645.
        "inventory_witnesses" => (
            "inventory-witnesses",
            vec!["--diff".into(), base.into(), head.into()],
            120,
        ),
        "comment_policy" => ("comment-policy", pair(), 600),
        "protected_dml_writers" => ("protected-dml-writers", pair(), 600),
        "hub_ingest_choke_point" => ("hub-ingest-choke-point", pair(), 120),
        "markdown_links" => ("markdown-links", pair(), 120),
        _ => return None,
    };
    Some((command, args, timeout))
}

/// #6898: the `seed-repo-guard` subcommand that prints the static plan of its
/// own build, `static-plan BASE HEAD [SOURCE_COMMIT=PATH]`: every gate of
/// [`REQUIRED`] in [`execution_order`] with the subcommand, arguments
/// ([`candidate_args`] included) and timeout [`command`] gives it. The deploy
/// installs the lander and this guard from one commit, so the installed guard's
/// plan is the plan the lander runs. The scoped runner, built from a newer
/// commit, judges each gate with the lander's guard exactly as that plan says,
/// so an argument or gate-list change since the deploy cannot turn into a red
/// the lander would never produce (nor hide one it would).
pub const PLAN_SUBCOMMAND: &str = "static-plan";
/// The schema of [`plan_json`].
pub const PLAN_SCHEMA: u64 = 1;
/// The repository path of this file.
pub const SOURCE_PATH: &str = "crates/rsi-scoped-receipt/src/static_guards.rs";
/// This file as built. A guard older than [`PLAN_SUBCOMMAND`] runs the plan of
/// its own copy of this file: a copy equal to this one is this build's plan.
pub const SOURCE: &str = include_str!("static_guards.rs");
/// The longest gate timeout a plan may name (the lander's static budget).
const PLAN_MAX_TIMEOUT: u64 = 30 * 60;

/// One gate of a static plan: `command` is `None` for `whitespace`, which is a
/// Git call rather than a guard subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedGate {
    pub name: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub timeout_seconds: u64,
}

/// This build's static plan over `base..head` (see [`PLAN_SUBCOMMAND`]).
#[must_use]
pub fn plan(base: &str, head: &str, candidate: Option<&str>) -> Vec<PlannedGate> {
    execution_order()
        .map(|name| match command(name, base, head) {
            Some((command, mut args, timeout_seconds)) => {
                args.extend(candidate_args(name, candidate));
                PlannedGate {
                    name: (*name).to_owned(),
                    command: Some(command.to_owned()),
                    args,
                    timeout_seconds,
                }
            }
            None => PlannedGate {
                name: (*name).to_owned(),
                command: None,
                args: Vec::new(),
                timeout_seconds: 120,
            },
        })
        .collect()
}

/// The printed form of a plan: `{"schema":1,"gates":[{name,command,args,timeout_seconds}]}`.
#[must_use]
pub fn plan_json(gates: &[PlannedGate]) -> serde_json::Value {
    serde_json::json!({
        "schema": PLAN_SCHEMA,
        "gates": gates
            .iter()
            .map(|gate| serde_json::json!({
                "name": gate.name,
                "command": gate.command,
                "args": gate.args,
                "timeout_seconds": gate.timeout_seconds,
            }))
            .collect::<Vec<_>>(),
    })
}

/// Read a plan another build printed. Anything but a well-formed plan of this
/// schema is an error: the caller fails closed on it.
pub fn parse_plan(text: &str) -> Result<Vec<PlannedGate>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text.trim()).map_err(|error| format!("not JSON: {error}"))?;
    if value["schema"].as_u64() != Some(PLAN_SCHEMA) {
        return Err(format!("schema is not {PLAN_SCHEMA}"));
    }
    let gates = value["gates"]
        .as_array()
        .filter(|gates| !gates.is_empty())
        .ok_or("no gates")?;
    let mut names = std::collections::BTreeSet::new();
    gates
        .iter()
        .map(|gate| {
            let name = gate["name"]
                .as_str()
                .filter(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                })
                .ok_or_else(|| format!("a gate has no valid name: {gate}"))?;
            if !names.insert(name.to_owned()) {
                return Err(format!("gate {name} is listed twice"));
            }
            let command = match &gate["command"] {
                serde_json::Value::Null => None,
                serde_json::Value::String(command)
                    if !command.is_empty() && !command.starts_with('-') =>
                {
                    Some(command.clone())
                }
                other => return Err(format!("gate {name}: invalid command {other}")),
            };
            let args = gate["args"]
                .as_array()
                .ok_or_else(|| format!("gate {name}: no argument list"))?
                .iter()
                .map(|arg| arg.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| format!("gate {name}: an argument is not a string"))?;
            let timeout_seconds = gate["timeout_seconds"]
                .as_u64()
                .filter(|seconds| (1..=PLAN_MAX_TIMEOUT).contains(seconds))
                .ok_or_else(|| format!("gate {name}: invalid timeout"))?;
            Ok(PlannedGate {
                name: name.to_owned(),
                command,
                args,
                timeout_seconds,
            })
        })
        .collect()
}

/// The gate names a copy of this file lists in [`REQUIRED`], or `None` when the
/// table cannot be found in it.
#[must_use]
pub fn required_in_source(source: &str) -> Option<std::collections::BTreeSet<String>> {
    let start = source.find("pub const REQUIRED: &[&str] = &[")?;
    let table = &source[start..];
    let table = &table[table.find("= &[")? + 4..];
    let table = &table[..table.find("];")?];
    let names: std::collections::BTreeSet<String> = table
        .split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect();
    (!names.is_empty()).then_some(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #6898: the plan a guard prints is the plan its own build runs, and only
    /// a well-formed plan is read back.
    #[test]
    fn the_printed_plan_is_this_builds_plan_and_reads_back_exactly() {
        let gates = plan("b", "h", Some("c=/p"));
        let order: Vec<&str> = execution_order().copied().collect();
        assert_eq!(
            gates.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
            order
        );
        for gate in &gates {
            let expected = command(&gate.name, "b", "h");
            assert_eq!(
                gate.command.as_deref(),
                expected.as_ref().map(|(c, _, _)| *c)
            );
        }
        let regressions = gates.iter().find(|g| g.name == RUNS_CANDIDATE).unwrap();
        assert_eq!(
            regressions.args[regressions.args.len() - 2..],
            [CANDIDATE_BINARY.to_owned(), "c=/p".into()]
        );
        let text = plan_json(&gates).to_string();
        assert_eq!(parse_plan(&text).unwrap(), gates);
        for bad in [
            "",
            "{}",
            r#"{"schema":2,"gates":[]}"#,
            r#"{"schema":1,"gates":[]}"#,
            r#"{"schema":1,"gates":[{"name":"x","command":"-x","args":[],"timeout_seconds":5}]}"#,
            r#"{"schema":1,"gates":[{"name":"x","command":"x","args":[1],"timeout_seconds":5}]}"#,
            r#"{"schema":1,"gates":[{"name":"x","command":"x","args":[],"timeout_seconds":0}]}"#,
            r#"{"schema":1,"gates":[{"name":"X y","command":"x","args":[],"timeout_seconds":5}]}"#,
            r#"{"schema":1,"gates":[{"name":"x","command":"x","args":[],"timeout_seconds":5},{"name":"x","command":"x","args":[],"timeout_seconds":5}]}"#,
        ] {
            assert!(parse_plan(bad).is_err(), "{bad}");
        }
        let required = required_in_source(SOURCE).unwrap();
        assert_eq!(required, REQUIRED.iter().map(|n| (*n).to_owned()).collect());
        assert_eq!(required_in_source("no table here"), None);
    }
    #[test]
    fn every_required_guard_has_one_command_or_is_whitespace() {
        let mut names = std::collections::BTreeSet::new();
        for name in REQUIRED {
            assert!(names.insert(name));
            assert_eq!(
                command(name, "base", "head").is_some(),
                *name != "whitespace"
            );
        }
        assert!(command("unknown", "base", "head").is_none());
        let order: Vec<&str> = execution_order().copied().collect();
        assert_eq!(order.len(), REQUIRED.len());
        assert_eq!(order.last(), Some(&RUNS_CANDIDATE));
        assert!(REQUIRED.iter().all(|name| order.contains(name)));
        assert_eq!(
            candidate_args("guard_regressions", Some("c=/p")),
            vec![CANDIDATE_BINARY.to_string(), "c=/p".into()]
        );
        assert_eq!(
            candidate_args("target_reclaim", Some("c=/p")),
            Vec::<String>::new()
        );
        assert_eq!(
            candidate_args("guard_regressions", None),
            Vec::<String>::new()
        );
        assert_eq!(
            command("duplicate_mounts", "base", "head"),
            Some(("duplicate-mounts", vec!["--root".into(), ".".into()], 1800))
        );
    }

    // #9507: point 3, the retired statements guard is in no required set and no plan of this build.
    #[test]
    fn the_retired_statements_guard_is_in_no_plan_9507() {
        assert!(!REQUIRED.contains(&"statements"));
        assert!(command("statements", "base", "head").is_none());
        assert!(plan("base", "head", None).iter().all(|gate| {
            gate.name != "statements" && gate.command.as_deref() != Some("statements")
        }));
        let listed = required_in_source(SOURCE).unwrap();
        assert!(!listed.contains("statements"));
    }
}
