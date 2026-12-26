//! #9516, finish line 3: the static check that keeps the seed's state and
//! names apart from the old harness's.
//!
//! It reads the non-test source of every workspace member and fails when a
//! line names the old harness's home, one of its environment variables, its
//! slices or units, its database, its helpers or its ref namespaces, or reads
//! the environment or builds the seed home around `rsi_common::identity`.
//! The identity module is the one place that may; everything else is on the
//! short allowlist below, each entry with its reason. An entry nothing needs
//! any more fails the test too, so the list cannot rot.
//!
//! The old names are assembled from pieces here so that this file would pass
//! its own rules.

use std::path::{Path, PathBuf};

/// The one module that carries the names and recognises the old harness: the
/// identity module and its list of what the old harness owns.
const IDENTITY: &[&str] = &[
    "crates/rsi-common/src/identity.rs",
    "crates/rsi-common/src/identity/old_harness.rs",
];

fn word(byte: Option<u8>) -> bool {
    byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Whether a name may start right after `before`: at the start of the line,
/// after a character that cannot be part of a name, or after a string escape
/// (`\n`, `\0`, `\t`, `\r`), whose letter is not part of the name either.
fn name_may_start_after(before: &str) -> bool {
    let bytes = before.as_bytes();
    let Some(last) = bytes.last().copied() else {
        return true;
    };
    if !word(Some(last)) {
        return true;
    }
    matches!(last, b'n' | b'0' | b't' | b'r') && bytes.len() >= 2 && bytes[bytes.len() - 2] == b'\\'
}

/// Every start of `needle` in `line` whose neighbours satisfy `ok(before, after)`.
fn hits(line: &str, needle: &str, ok: impl Fn(&str, &str) -> bool) -> bool {
    let mut from = 0;
    while let Some(at) = line[from..].find(needle) {
        let start = from + at;
        if ok(&line[..start], &line[start + needle.len()..]) {
            return true;
        }
        from = start + 1;
    }
    false
}

fn old(parts: &[&str]) -> String {
    parts.concat()
}

struct Rule {
    name: &'static str,
    /// Whether comment lines are checked too.
    comments: bool,
    hit: Box<dyn Fn(&str) -> bool>,
}

fn rules() -> Vec<Rule> {
    let home = old(&[".r", "si"]);
    let env: Vec<String> = [
        ["R", "SI_"],
        ["R", "SID_"],
        ["MOTHER", "SHIP_"],
        ["MOTHER", "SHIPD_"],
        ["FLY", "WHEEL_"],
        ["FLY", "WHL_"],
    ]
    .iter()
    .map(|parts| old(parts))
    .collect();
    let units: Vec<String> = [
        ["rsi", ".slice"],
        ["rsi", "-workers"],
        ["rsi", "-build.slice"],
        ["rsi", "-job-"],
        ["rsid", "-scope.env"],
        ["rsid", ".service"],
        ["rsi", "-lander-"],
    ]
    .iter()
    .map(|parts| old(parts))
    .collect();
    let worker_unit = old(&["rsi", "-worker-"]);
    let database = old(&["rsi", ".db"]);
    let helpers: Vec<(String, &'static str)> = vec![
        (old(&["rsi", "-rpc"]), ".rs"),
        (old(&["rsi", "-agent-mcp"]), ".rs"),
        (old(&["rsi", "-build-rustc"]), "\u{0}"),
        (old(&["rsi", "-repo-guard"]), "s"),
    ];
    let shim = old(&["rsi", "-turn-shim"]);
    let programs: Vec<String> = [["\"rsi", "-eval\""], ["\"rsi", "-spill\""]]
        .iter()
        .map(|parts| old(parts))
        .collect();
    let refs: Vec<String> = [["refs/", "rsi/"], ["refs/heads/", "rsi/"], ["\"", "rsi/"]]
        .iter()
        .map(|parts| old(parts))
        .collect();
    let socket = old(&["daemon", ".sock"]);
    let seed_home = old(&[".rsi", "-seed"]);
    vec![
        Rule {
            name: "old_home",
            comments: true,
            hit: Box::new(move |line| {
                hits(line, &home, |before, after| {
                    let next = after.as_bytes().first().copied();
                    !word(before.as_bytes().last().copied())
                        && !word(next)
                        && next != Some(b'-')
                        // A project's own configuration files keep their name.
                        && !["/project.toml", "/jobs.toml", "/skills.json"]
                            .iter()
                            .any(|file| after.starts_with(file))
                })
            }),
        },
        Rule {
            name: "old_env",
            comments: true,
            hit: Box::new(move |line| {
                env.iter()
                    .any(|prefix| hits(line, prefix, |before, _| name_may_start_after(before)))
            }),
        },
        Rule {
            name: "old_unit",
            comments: true,
            hit: Box::new(move |line| {
                units.iter().any(|unit| hits(line, unit, |_, _| true))
                    // The crate `rsi-worker-fence` keeps its name.
                    || hits(line, &worker_unit, |_, after| !after.starts_with("fence"))
                    || hits(line, &database, |before, _| {
                        let before = before.as_bytes().last().copied();
                        !word(before) && !matches!(before, Some(b'.' | b'-'))
                    })
            }),
        },
        Rule {
            name: "old_helper",
            comments: true,
            hit: Box::new(move |line| {
                helpers.iter().any(|(helper, source_suffix)| {
                    // `src/bin/rsi-rpc.rs` and the crate `rsi-repo-guards` keep their names.
                    hits(line, helper, |_, after| !after.starts_with(source_suffix))
                })
                    // The crate `rsi-turn-shim` and its source file keep their names.
                    || hits(line, &shim, |_, after| {
                        !after.starts_with(".rs") && !after.starts_with('/')
                    })
                    || programs.iter().any(|program| line.contains(program))
            }),
        },
        Rule {
            name: "old_ref",
            comments: true,
            hit: Box::new(move |line| refs.iter().any(|name| line.contains(name))),
        },
        Rule {
            name: "socket_name",
            comments: false,
            hit: Box::new(move |line| line.contains(&socket)),
        },
        Rule {
            name: "seed_home_literal",
            comments: false,
            // The seed home at the start of a literal or behind an interpolated
            // directory: a path being built. Prose that mentions `~/.rsi-seed` in
            // the middle of a message builds nothing and is not caught.
            hit: Box::new(move |line| {
                hits(line, &seed_home, |before, _| {
                    before.ends_with('"')
                        || before.ends_with("\"~/")
                        || before.ends_with("\"/")
                        || before.ends_with("}/")
                })
            }),
        },
        Rule {
            name: "direct_env",
            comments: false,
            hit: Box::new(|line| {
                // The call, with a turbofish or blanks before its parenthesis.
                let squeezed = line.trim_start().replace(" (", "(").replace(" ::", "::");
                [
                    "env::var(",
                    "env::var_os(",
                    "env::vars(",
                    "env::vars_os(",
                    "env::var::<",
                    "env::var_os::<",
                ]
                .iter()
                .any(|call| {
                    hits(&squeezed, call, |before, _| !word(before.as_bytes().last().copied()))
                })
                    // The functions imported, so that a bare `var(..)` reads the environment.
                    || (squeezed.starts_with("use std::env::")
                        && ["var", "var_os", "vars", "vars_os"].iter().any(|name| {
                            hits(&squeezed, name, |before, after| {
                                !word(before.as_bytes().last().copied())
                                    && !word(after.as_bytes().first().copied())
                            })
                        }))
                    // The C library and the dotenv crates read it too.
                    || squeezed.contains("getenv(")
                    || squeezed.contains("dotenvy::")
                    || squeezed.contains("dotenv::var")
            }),
        },
    ]
}

/// The recursive deletes of the tree by name, matched as whole identifiers: a
/// call, a turbofish, a blank before the parenthesis, a function value and an
/// import all name one. `identity::remove_dir_all_owned` is a different
/// identifier and is not matched. Beside the standard function: the tree's own
/// `remove_tree` helpers, `clear_directory` (the release target's), and the
/// `REMOVEDIR` flag of a hand-rolled `unlinkat` walk.
const RECURSIVE_DELETE_NAMES: [&str; 5] = [
    "remove_dir_all",
    "remove_tree",
    "remove_tree_budgeted",
    "clear_directory",
    "REMOVEDIR",
];

/// #9517, item 4: the files of non-test source that still delete recursively
/// by one of [`RECURSIVE_DELETE_NAMES`], in the order the scan reads them.
/// Each takes the root it deletes under from a caller or from the seed home;
/// none asks the old harness's list itself. The canary scratch
/// (`rsi-worker-fence`, `rsid-providers` `worker_isolation`) is the family
/// already moved to `identity::remove_dir_all_owned`.
const RAW_RECURSIVE_DELETES: &[&str] = &[
    "crates/rsi-common/src/asset_fs.rs",
    "crates/rsi-common/src/input_assets.rs",
    "crates/rsi-common/src/trash_prune.rs",
    "crates/rsid-config/src/model_control/validator.rs",
    "crates/rsid-config/src/pinned_remote.rs",
    "crates/rsid-core/src/sandbox_git/hook_isolation.rs",
    "crates/rsid-leaf/src/structured_handoff.rs",
    "crates/rsid-ops/src/cold_compact.rs",
    "crates/rsid-ops/src/deploy_staging_prune/retired.rs",
    "crates/rsid-ops/src/project_files/write/fsx.rs",
    "crates/rsid-ops/src/reaper.rs",
    "crates/rsid-ops/src/release_target/cleanup.rs",
    "crates/rsid-ops/src/release_target/queue.rs",
    "crates/rsid-ops/src/release_target.rs",
    "crates/rsid-ops/src/sandbox_private.rs",
    "crates/rsid-ops/src/shared_target_prune.rs",
    "crates/rsid-ops/src/shared_target_reclaim.rs",
    "crates/rsid-ops/src/skill_delivery.rs",
    "crates/rsid-ops/src/stray_target_reclaim.rs",
    "crates/rsid-providers/src/codex/history_home.rs",
    "crates/rsid-providers/src/worker_isolation/codex_home.rs",
    "crates/rsid-store/src/sandbox/execution_scratch.rs",
    "crates/rsid-store/src/sandbox/git_worktree/private_layout/fenced_ingest.rs",
    "crates/rsid-store/src/sandbox/git_worktree/private_layout.rs",
    "crates/rsid-store/src/sandbox/git_worktree.rs",
    "crates/rsid-store/src/store/cold_archive/reclaim.rs",
    "crates/rsid-store/src/store/provider_turn_custody.rs",
];

/// `(path suffix, rule, line fragment, reason)`. An entry exempts, in that
/// file, the lines that contain the fragment from that rule: a line, not the
/// file (#9517).
const ALLOW: &[(&str, &str, &str, &str)] = &[
    (
        "crates/rsi-common/src/agent_deploy.rs",
        "old_helper",
        "rsi-",
        "names not yet the seed's (#9517, warning repo_guard_local_bin_and_unrenamed_helpers): the deploy lists still carry the eval runner and the spill wrapper under their old names; nothing in the tree installs or runs a deploy",
    ),
    (
        "crates/rsi-common/src/bench_runner.rs",
        "old_helper",
        "RUNNER_EXECUTABLE",
        "a name not yet the seed's (#9517): the eval runner is looked up beside the running executable only, never on PATH or in the old installation",
    ),
    (
        "crates/rsi-common/src/boundary_mail_hook/test_guard.rs",
        "old_helper",
        "cargo-slot",
        "a name not yet the seed's (#9517): recognises the spill wrapper as a program word of an agent's command; it runs nothing",
    ),
    (
        "crates/rsi-common/src/spill.rs",
        "old_helper",
        "spill",
        "a name not yet the seed's (#9517): the spill wrapper's argv[0] label and the test that a command is already wrapped; neither looks a program up",
    ),
    (
        "crates/rsid-leaf/src/dotenv.rs",
        "direct_env",
        "from_path",
        "loads the seed home's own .env file; it reads no variable of the process",
    ),
    (
        "/build.rs",
        "direct_env",
        "env::var",
        "a build script reads Cargo's build variables and cannot link the crate it builds",
    ),
    (
        "crates/rsi-common/build_support/build_identity.rs",
        "direct_env",
        "env::var",
        "compiled into build scripts as well as the library; reads the build's SHA and sandbox base",
    ),
    (
        "crates/rsi-common/build_support/build_identity.rs",
        "seed_home_literal",
        "sandboxes",
        "compiled into build scripts, which cannot name the identity module; no runtime caller uses its sandbox base",
    ),
    (
        "crates/rsid-config/src/settlement_declaration.rs",
        "old_home",
        "component",
        "names a project's own configuration directory in a path rule's message, not a home",
    ),
    (
        "crates/rsid-store/src/store/migrations/v084.rs",
        "old_ref",
        "refs/",
        "the V85 migration refuses a V84 catalog whose SQL differs by one byte, so the closure tables' CHECK constraints keep the old ref spelling; no kept crate writes those tables",
    ),
    (
        "crates/rsid-store/src/store/cohort_settlement.rs",
        "old_ref",
        "refs/heads/",
        "the V95 migration refuses a V94 settlement catalog whose SQL differs, so the settlement tables' source_ref CHECK keeps the old branch spelling; a seed branch cannot be stored there until a new migration relaxes it",
    ),
    (
        "crates/rsid-store/src/store/migrations/v169.rs",
        "old_unit",
        "worker_scope GLOB",
        "a released migration is not edited (#9517): its CHECK keeps the old worker-scope spelling, and the store's accessor carries the seed's (identity::STORED_WORKER_SCOPE_PREFIX)",
    ),
];

fn workspace_root() -> PathBuf {
    Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels above this crate")
        .to_path_buf()
}

// #9627: true when an entry's top crate directory (`crates/<crate>`) exists under `root`,
// #9627: or when the suffix is crate-agnostic (such as `/build.rs`).
fn entry_crate_exists(root: &Path, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("crates/") else {
        return true;
    };
    let Some((krate, _)) = rest.split_once('/') else {
        return true;
    };
    root.join("crates").join(krate).exists()
}

fn is_test_tree(relative: &str) -> bool {
    relative.contains("/tests/") || relative.contains("/benches/")
}

fn named_like_a_test(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    name.ends_with("tests.rs") || name.ends_with("test.rs")
}

/// One `mod name;` or `#[path = "..."]` line of a source file, and whether the
/// attributes above it gate it on `test` (`cfg(test)`, `cfg(all(test, ..))`,
/// or the test seam `cfg(any(test, feature = "test-seam"))`, which a release
/// build refuses).
struct Declaration {
    /// The declaring file, relative to the root.
    from: String,
    /// The module name of a `mod name;` line.
    module: Option<String>,
    /// The file a `#[path]` attribute names, as written.
    path: Option<String>,
    test_gated: bool,
}

fn declarations(relative: &str, text: &str) -> Vec<Declaration> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let module = ["mod ", "pub mod ", "pub(crate) mod ", "pub(super) mod "]
            .iter()
            .find_map(|start| trimmed.strip_prefix(start))
            .or_else(|| {
                trimmed
                    .strip_prefix("pub(in ")
                    .and_then(|rest| rest.split_once(") mod "))
                    .map(|(_, rest)| rest)
            })
            .and_then(|rest| rest.strip_suffix(';'))
            .map(str::to_string);
        let Some(module) = module else {
            continue;
        };
        let mut path = None;
        let mut test_gated = false;
        for above in lines[..index].iter().rev() {
            let above = above.trim();
            if let Some(named) = above
                .strip_prefix("#[path = \"")
                .and_then(|rest| rest.strip_suffix("\"]"))
            {
                path = Some(named.to_string());
            } else if above.starts_with("#[cfg(") {
                test_gated |= above.starts_with("#[cfg(test)]")
                    || above.starts_with("#[cfg(all(test")
                    || above.starts_with("#[cfg(any(test, feature = \"test-seam\"))]");
            } else if !(above.starts_with("#[") || above.starts_with("//")) {
                break;
            }
        }
        found.push(Declaration {
            from: relative.to_string(),
            module: Some(module),
            path,
            test_gated,
        });
    }
    found
}

/// Whether the file `relative`, which is named like a test file, is one: some
/// source declares it as a module behind a `test` gate, or a file that is
/// itself test-only declares it. A file nothing declares, or one declared
/// without the gate (`pub mod executed_tests;`), is production source and is
/// read (#9517).
fn declared_test_only(relative: &str, all: &[Declaration], depth: usize) -> bool {
    let (dir, name) = relative.rsplit_once('/').unwrap_or(("", relative));
    let stem = name.trim_end_matches(".rs");
    let parent_module_file = format!("{dir}.rs");
    let declarers = all.iter().filter(|declaration| {
        let (from_dir, from_name) = declaration
            .from
            .rsplit_once('/')
            .unwrap_or(("", &declaration.from));
        match &declaration.path {
            // `#[path = "x_tests.rs"]` beside the declaring file, or a path
            // below or above it that ends in this file's name and directory.
            Some(path) => {
                let target = format!("{from_dir}/{path}");
                normalized(&target) == relative
            }
            None => {
                declaration.module.as_deref() == Some(stem)
                    && ((from_dir == dir && matches!(from_name, "mod.rs" | "lib.rs" | "main.rs"))
                        || declaration.from == parent_module_file)
            }
        }
    });
    let mut any = false;
    for declaration in declarers {
        any = true;
        let from_a_test_file = depth < 4
            && (is_test_tree(&declaration.from)
                || (named_like_a_test(&declaration.from)
                    && declared_test_only(&declaration.from, all, depth + 1)));
        if !(declaration.test_gated || from_a_test_file) {
            return false;
        }
    }
    any
}

/// `a/b/../c.rs` as `a/c.rs`.
fn normalized(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out.join("/")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() != "target" {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

/// The lines of `text` that are not inside an inline test module, numbered
/// from 1, and whether a test module was still open at the end of the file.
/// A test module is an item whose attributes include `#[cfg(test)]` (or a
/// `cfg(all(test, ...))`) and whose `mod name {` line is closed by a `}` at
/// the same indentation, which is how rustfmt lays every module out; a comment
/// or blanks behind that `}` do not hide it. A module that is never closed
/// that way would hide the rest of the file, so the caller fails on it.
fn production_lines(text: &str) -> (Vec<(usize, &str)>, bool) {
    let mut kept = Vec::new();
    let mut pending_test_attribute = false;
    let mut skip_until: Option<String> = None;
    for (index, line) in text.lines().enumerate() {
        if let Some(close) = &skip_until {
            let closes = line.strip_prefix(close.as_str()).is_some_and(|rest| {
                let rest = rest.trim();
                rest.is_empty() || rest.starts_with("//")
            });
            if closes {
                skip_until = None;
            }
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("#[cfg(test)]") || trimmed.starts_with("#[cfg(all(test") {
            pending_test_attribute = true;
            continue;
        }
        if pending_test_attribute {
            if trimmed.starts_with("#[") || trimmed.starts_with("//") {
                continue;
            }
            pending_test_attribute = false;
            let is_module = trimmed.starts_with("mod ")
                || trimmed.starts_with("pub mod ")
                || trimmed.starts_with("pub(crate) mod ")
                || trimmed.starts_with("pub(super) mod ");
            if is_module && trimmed.trim_end().ends_with('{') {
                let indent = &line[..line.len() - trimmed.len()];
                skip_until = Some(format!("{indent}}}"));
                continue;
            }
            if is_module {
                // `#[cfg(test)] mod tests;` names a test file; nothing to skip here.
                continue;
            }
        }
        kept.push((index + 1, line));
    }
    (kept, skip_until.is_some())
}

fn is_comment(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("//") || trimmed.starts_with('*')
}

/// Every source file under `crates/`, relative to the root, with its text.
fn sources() -> Vec<(String, String)> {
    let root = workspace_root();
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files);
    files.sort();
    files
        .iter()
        .filter_map(|file| {
            let relative = file
                .strip_prefix(&root)
                .expect("under the root")
                .to_string_lossy()
                .replace('\\', "/");
            Some((relative, std::fs::read_to_string(file).ok()?))
        })
        .collect()
}

#[test]
fn non_test_source_names_the_old_harness_only_in_the_identity_module() {
    let root = workspace_root();
    // #9627: full Rsi / rsi-seed workspaces carry crates/seedd; standalone 2-crate protocol-rsi-seed carries rsi-scoped-receipt + rsi-common.
    let full_workspace = root.join("crates/seedd").exists();
    let sources = sources();
    let min_sources = if full_workspace { 1000 } else { 200 };
    assert!(
        sources.len() > min_sources,
        "the scan found only {} files",
        sources.len()
    );
    let declared: Vec<Declaration> = sources
        .iter()
        .flat_map(|(relative, text)| declarations(relative, text))
        .collect();
    let rules = rules();
    let active_allow: Vec<&(&str, &str, &str, &str)> = if full_workspace {
        ALLOW.iter().collect()
    } else {
        ALLOW
            .iter()
            .filter(|(suffix, _, _, _)| entry_crate_exists(&root, suffix))
            .collect()
    };
    let mut violations = Vec::new();
    let mut used = vec![false; active_allow.len()];
    let mut scanned = 0_usize;
    let mut raw_recursive_deletes: Vec<String> = Vec::new();
    let mut read_although_named_like_a_test = Vec::new();
    for (relative, text) in &sources {
        if is_test_tree(relative) || IDENTITY.contains(&relative.as_str()) {
            continue;
        }
        if named_like_a_test(relative) {
            if declared_test_only(relative, &declared, 0) {
                continue;
            }
            read_although_named_like_a_test.push(relative.as_str());
        }
        scanned += 1;
        let (lines, unterminated) = production_lines(text);
        if unterminated {
            violations.push(format!(
                "{relative}: [unterminated_test_module] an inline test module is not closed by a \
                 `}}` at its own indentation, so the rest of the file was not read"
            ));
        }
        for (number, line) in lines {
            if !is_comment(line)
                && RECURSIVE_DELETE_NAMES.iter().any(|name| {
                    hits(line, name, |before, after| {
                        !word(before.as_bytes().last().copied())
                            && !word(after.as_bytes().first().copied())
                    })
                })
                && raw_recursive_deletes.last() != Some(relative)
            {
                raw_recursive_deletes.push(relative.clone());
            }
            for rule in &rules {
                if (!rule.comments && is_comment(line)) || !(rule.hit)(line) {
                    continue;
                }
                let allowed = active_allow.iter().position(|(suffix, name, fragment, _)| {
                    *name == rule.name && relative.ends_with(suffix) && line.contains(fragment)
                });
                match allowed {
                    Some(entry) => used[entry] = true,
                    None => violations.push(format!(
                        "{relative}:{number}: [{}] {}",
                        rule.name,
                        line.trim()
                    )),
                }
            }
        }
    }
    let min_scanned = if full_workspace { 1000 } else { 150 };
    assert!(
        scanned > min_scanned,
        "only {scanned} non-test files were read"
    );
    // #9517: a recursive delete asks the old harness's list (`identity::remove_dir_all_owned`)
    // or its file is on the inventory below. A file that is not listed fails here, and so does
    // a listed file that no longer deletes directly, so the inventory only shrinks.
    // #9627: scope inventory to crates present under root when running in standalone 2-crate protocol-rsi-seed.
    let listed: Vec<&str> = if full_workspace {
        RAW_RECURSIVE_DELETES.to_vec()
    } else {
        RAW_RECURSIVE_DELETES
            .iter()
            .copied()
            .filter(|path| entry_crate_exists(&root, path))
            .collect()
    };
    let found: Vec<&str> = raw_recursive_deletes.iter().map(String::as_str).collect();
    assert!(
        found == listed,
        "the files that call `remove_dir_all` directly are not the inventory \
         RAW_RECURSIVE_DELETES. Use rsi_common::identity::remove_dir_all_owned for a new \
         delete; remove a file from the list when its last direct call is gone. Found:\n{}",
        found
            .iter()
            .map(|file| format!("    \"{file}\","))
            .collect::<Vec<_>>()
            .join("\n")
    );
    // The production module the first version of this check skipped by its name.
    // #9627: executed_tests.rs belongs to rsid-ops, which is absent in standalone 2-crate protocol-rsi-seed.
    if full_workspace {
        assert!(
            read_although_named_like_a_test.contains(&"crates/rsid-ops/src/executed_tests.rs"),
            "{read_although_named_like_a_test:?}"
        );
    }
    let shown: Vec<&str> = violations.iter().take(80).map(String::as_str).collect();
    assert!(
        violations.is_empty(),
        "{} line(s) name the old harness or go around rsi_common::identity (first {}):\n{}\n\
         Use the constants and functions of crates/rsi-common/src/identity.rs. To rename \
         the seed later: edit that file, then rename the same tokens across crates/ \
         (this test lists what was missed).",
        violations.len(),
        shown.len(),
        shown.join("\n")
    );
    let stale: Vec<String> = active_allow
        .iter()
        .zip(&used)
        .filter(|(_, used)| !**used)
        .map(|((suffix, rule, _, _), _)| format!("{suffix} [{rule}]"))
        .collect();
    assert!(
        stale.is_empty(),
        "allowlist entries that nothing needs any more: {stale:?}"
    );
}

/// #9517, outcome 4: every binary of the tree sheds the old harness's
/// environment before it does anything. `enter_process` is the first statement
/// of every `main`, a `main` is never the runtime's (`async fn main` starts
/// threads first), and the three crates that cannot depend on `rsi-common`
/// include the one list by path instead of keeping their own.
#[test]
fn every_binary_enters_the_process_first() {
    let sources = sources();
    let mut binaries = Vec::new();
    let mut wrong = Vec::new();
    for (relative, text) in &sources {
        let is_binary_root = relative.ends_with("/src/main.rs")
            || relative
                .rsplit_once('/')
                .is_some_and(|(dir, _)| dir.ends_with("/src/bin"));
        if !is_binary_root {
            continue;
        }
        binaries.push(relative.as_str());
        let lines: Vec<&str> = text.lines().collect();
        let Some(main_at) = lines
            .iter()
            .position(|line| line.starts_with("fn main(") || line.starts_with("async fn main("))
        else {
            wrong.push(format!("{relative}: no `fn main` at the start of a line"));
            continue;
        };
        if lines[main_at].starts_with("async") {
            wrong.push(format!(
                "{relative}: `main` is async; the runtime starts before it"
            ));
        }
        let first_statement = lines[main_at + 1..]
            .iter()
            .map(|line| line.trim())
            .find(|line| !line.is_empty() && !line.starts_with("//"))
            .unwrap_or("");
        let call = first_statement
            .strip_prefix("let removed = ")
            .unwrap_or(first_statement);
        let through_the_crate = call == "rsi_common::identity::enter_process();"
            || call == "identity::enter_process();";
        let through_the_file = call == "old_harness::enter_process();"
            && lines.windows(2).any(|pair| {
                pair[0].trim().starts_with("#[path = \"")
                    && pair[0]
                        .trim()
                        .ends_with("rsi-common/src/identity/old_harness.rs\"]")
                    && pair[1].trim() == "mod old_harness;"
            });
        if !(through_the_crate || through_the_file) {
            wrong.push(format!(
                "{relative}: the first statement of `main` is `{first_statement}`"
            ));
        }
    }
    // #9627: standalone 2-crate protocol-rsi-seed carries 9 binaries (8 in rsi-common + 1 in rsi-scoped-receipt).
    let min_binaries = if workspace_root().join("crates/seedd").exists() {
        13
    } else {
        9
    };
    assert!(binaries.len() >= min_binaries, "found only {binaries:?}");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// #9517, invariant part 2: a file that asks the kill guard about an agent's
/// shell command asks the old-harness guard about it too.
#[test]
fn every_shell_guard_site_consults_the_old_harness_list() {
    let asks_kill_guard = old(&["kill_guard::broad_kill_", "refusal_in("]);
    let mut sites = 0;
    for (relative, text) in sources() {
        if is_test_tree(&relative) || relative.ends_with("/kill_guard.rs") {
            continue;
        }
        let (lines, _) = production_lines(&text);
        if lines
            .iter()
            .any(|(_, line)| line.contains(&asks_kill_guard))
        {
            sites += 1;
            assert!(
                lines.iter().any(
                    |(_, line)| line.contains("old_harness_guard::command_refusal")
                        || line.contains("render_old_harness_denial(event)")
                ),
                "{relative} asks the kill guard and not the old-harness guard"
            );
        }
    }
    // #9627: standalone 2-crate protocol-rsi-seed carries the rsi-common boundary_mail_hook shell guard site.
    let min_sites = if workspace_root().join("crates/seedd").exists() {
        3
    } else {
        1
    };
    assert!(sites >= min_sites, "only {sites} shell guard sites found");
}

#[test]
fn every_rule_catches_what_it_is_for_and_passes_the_seeds_own_names() {
    let rules = rules();
    let fires = |name: &str, line: &str| {
        rules
            .iter()
            .find(|rule| rule.name == name)
            .is_some_and(|rule| (rule.hit)(line))
    };
    let cases: Vec<(&str, String)> = vec![
        ("old_home", old(&["home.join(\".r", "si\")"])),
        ("old_home", old(&["// lives in ~/.r", "si/sandboxes"])),
        ("old_home", old(&["format!(\"{home}/.r", "si/install\")"])),
        ("old_env", old(&["std::env::var(\"R", "SI_SOCKET\")"])),
        ("old_env", old(&["concat!(\"R", "SI_\", $suffix)"])),
        ("old_env", old(&["&[\"MOTHER", "SHIP_SOCKET\"]"])),
        ("old_env", old(&["\"R", "SID_PROFILE\""])),
        ("old_env", old(&["\"#!/bin/sh\\nR", "SI_FIXTURE=1 exec\""])),
        (
            "old_env",
            old(&["b\"HOME=/h\\0R", "SI_SESSION_ID=env\\0\""]),
        ),
        ("old_unit", old(&["--slice=rsi", "-workers.slice"])),
        ("old_unit", old(&[".join(\"rsi", ".slice\")"])),
        ("old_unit", old(&["format!(\"rsi", "-worker-{id}.scope\")"])),
        ("old_unit", old(&["starts_with(\"rsi", "-job-\")"])),
        ("old_unit", old(&["data_dir.join(\"rsi", ".db\")"])),
        ("old_unit", old(&["\"rsid", "-scope.env\""])),
        ("old_helper", old(&["dir.join(\"rsi", "-rpc\")"])),
        ("old_helper", old(&["dir.join(\"rsi", "-agent-mcp\")"])),
        (
            "old_helper",
            old(&["executable_on_path(\"rsi", "-build-rustc\")"]),
        ),
        ("old_helper", old(&[".join(\"rsi", "-turn-shim\")"])),
        ("old_ref", old(&["format!(\"refs/", "rsi/sources/{id}\")"])),
        ("old_ref", old(&["format!(\"", "rsi/{id}\")"])),
        ("socket_name", old(&["data_path(\"daemon", ".sock\")"])),
        ("seed_home_literal", old(&["home.join(\".rsi", "-seed\")"])),
        ("direct_env", "std::env::var(name)".to_string()),
        ("direct_env", "if env::var_os(KEY).is_some() {".to_string()),
        (
            "direct_env",
            "for (k, v) in std::env::vars_os() {".to_string(),
        ),
        (
            "direct_env",
            "let home = std::env::var::<&str>(\"HOME\");".to_string(),
        ),
        ("direct_env", "std::env::var (name)".to_string()),
        ("direct_env", "use std::env::{self, var_os};".to_string()),
        ("direct_env", "use std::env::var;".to_string()),
        (
            "direct_env",
            "unsafe { libc::getenv(name.as_ptr()) }".to_string(),
        ),
        ("direct_env", "dotenvy::var(\"HOME\")".to_string()),
        ("old_unit", old(&["--property=PartOf=rsi", "d.service"])),
        (
            "old_unit",
            old(&["const PREFIX: &str = \"rsi", "-lander-\";"]),
        ),
        (
            "old_helper",
            old(&["dir.join(\"bin/rsi", "-turn-shim.exe\")"]),
        ),
        ("old_helper", old(&["format!(\"{dir}/rsi", "-turn-shim\")"])),
        (
            "old_helper",
            old(&["const RUNNER: &str = \"rsi", "-eval\";"]),
        ),
        ("seed_home_literal", old(&["\"~/.rsi", "-seed/x\""])),
        (
            "seed_home_literal",
            old(&["format!(\"{h}/.rsi", "-seed\")"]),
        ),
    ];
    for (rule, line) in &cases {
        assert!(fires(rule, line), "{rule} does not catch: {line}");
    }
    let clean = [
        "rsi_common::identity::home().join(\"sandboxes\")",
        "rsi_common::identity::env_var(\"SEED_SOCKET\")",
        "crate::identity::env_var_os(name)",
        "root.join(\".rsi-tmp\")",
        "pub const PROFILE_PATH: &str = rsi_common::identity::PROJECT_PROFILE_PATH;",
        "declare it in .rsi/project.toml or .rsi/jobs.toml",
        "\"application/vnd.rsi.canvas.graph3d+json;version=1\"",
        "--slice=seed-workers.slice",
        "format!(\"refs/seed/sources/{id}\")",
        "crates/rsi-worker-fence/src/host.rs",
        "crates/rsi-common/src/bin/rsi-rpc.rs",
        "crates/rsi-repo-guards/src/store_boundary.rs",
        "// the old daemon's socket is refused",
        "let index = git_dir.join(format!(\"index.rsi-{operation_id}\"));",
    ];
    for line in clean {
        for rule in &rules {
            assert!(!(rule.hit)(line), "{} wrongly catches: {line}", rule.name);
        }
    }
}

#[test]
fn inline_test_modules_are_not_read_and_what_follows_them_is() {
    let text = "fn a() {}\n#[cfg(test)]\nmod tests {\n    fn inner() {\n    }\n}\nfn after() {}\n    #[cfg(test)]\n    mod nested {\n        fn x() {}\n    }\nfn last() {}\n#[cfg(test)]\nmod tests_in_a_file;\nfn tail() {}\n#[cfg(test)]\nmod commented {\n    fn y() {}\n} // tests\nfn seen() {}\n";
    let (lines, unterminated) = production_lines(text);
    let kept: Vec<&str> = lines.into_iter().map(|(_, line)| line).collect();
    assert_eq!(
        kept,
        [
            "fn a() {}",
            "fn after() {}",
            "fn last() {}",
            "fn tail() {}",
            "fn seen() {}"
        ]
    );
    assert!(!unterminated);
    // A module that never closes at its own indentation is reported, not obeyed.
    let (_, unterminated) =
        production_lines("#[cfg(test)]\nmod tests {\n    fn x() {}\n    }\nfn hidden() {}\n");
    assert!(unterminated);
}

#[test]
fn a_file_named_like_a_test_is_skipped_only_when_a_test_gate_declares_it() {
    let lib = "pub mod executed_tests;\n#[cfg(test)]\nmod unit_tests;\n#[cfg(any(test, feature = \"test-seam\"))]\npub mod seam_tests;\n#[cfg(test)]\n#[path = \"../far_tests.rs\"]\nmod far;\n";
    let mut all = declarations("crates/x/src/inner/mod.rs", lib);
    all.extend(declarations(
        "crates/x/src/unit_tests.rs",
        "mod nested_tests;\n",
    ));
    all.extend(declarations(
        "crates/x/src/lib.rs",
        "#[cfg(test)]\nmod unit_tests;\n",
    ));
    let test_only = |file: &str| declared_test_only(file, &all, 0);
    assert!(!test_only("crates/x/src/inner/executed_tests.rs"));
    assert!(test_only("crates/x/src/inner/unit_tests.rs"));
    assert!(test_only("crates/x/src/inner/seam_tests.rs"));
    assert!(test_only("crates/x/src/far_tests.rs"));
    assert!(!test_only("crates/x/src/inner/undeclared_tests.rs"));
    // Declared, without a gate of its own, by a file that is itself test-only.
    assert!(test_only("crates/x/src/unit_tests/nested_tests.rs"));
}

/// #9517: test code is outside the rules above (its fixtures spell every old
/// name), and a test binary of this tree sees the operator's real home. The
/// one thing checked in test code too is the join that reaches the old
/// harness for real: the old home's name joined onto the real user home
/// (`HOME`, `home_dir()`) on the same line or within the two lines above.
#[test]
fn no_source_test_code_included_joins_the_old_home_onto_the_real_home() {
    let join = old(&["join(\".r", "si"]);
    let real_home = ["home_dir()", "\"HOME\""];
    let mut found = Vec::new();
    for (relative, text) in sources() {
        if IDENTITY.contains(&relative.as_str()) || relative.ends_with("/tests/seed_names.rs") {
            continue;
        }
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            let joins_old_home = hits(line, &join, |_, after| {
                after.starts_with('"') || after.starts_with('/')
            });
            if !joins_old_home {
                continue;
            }
            let near = &lines[index.saturating_sub(2)..=index];
            if near
                .iter()
                .any(|line| real_home.iter().any(|name| line.contains(name)))
            {
                found.push(format!("{relative}:{}: {}", index + 1, line.trim()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "the old harness's home is joined onto the real user home:\n{}",
        found.join("\n")
    );
}
