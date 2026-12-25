//! #1380 step 4: the rules of `crates/rsi-common/tests/seed_names.rs`, run over
//! the two terminal crates only. The core's own check counts a tree of more
//! than a thousand files and lists crates this tree lacks, so it cannot pass
//! here; this port reads the same lines with the same rules and has no
//! allowlist, so every hit in these crates is a finding.

use std::path::{Path, PathBuf};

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

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
            continue;
        }
        if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

/// Every source file of the two terminal crates, relative to the root.
fn sources() -> Vec<(String, String)> {
    let root = Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels above this crate")
        .to_path_buf();
    let mut files = Vec::new();
    rust_files(&root.join("crates/rsi"), &mut files);
    rust_files(&root.join("crates/rsi-tui-base"), &mut files);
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
fn terminal_source_names_the_old_harness_nowhere_and_reads_the_environment_only_through_identity() {
    let sources = sources();
    let declared: Vec<Declaration> = sources
        .iter()
        .flat_map(|(relative, text)| declarations(relative, text))
        .collect();
    let rules = rules();
    let mut violations = Vec::new();
    let mut scanned = 0_usize;
    for (relative, text) in &sources {
        if is_test_tree(relative) {
            continue;
        }
        if named_like_a_test(relative) && declared_test_only(relative, &declared, 0) {
            continue;
        }
        scanned += 1;
        let (lines, unterminated) = production_lines(text);
        if unterminated {
            violations.push(format!("{relative}: an inline test module is not closed"));
        }
        for (number, line) in lines {
            for rule in &rules {
                if (!rule.comments && is_comment(line)) || !(rule.hit)(line) {
                    continue;
                }
                violations.push(format!(
                    "{relative}:{number}: [{}] {}",
                    rule.name,
                    line.trim()
                ));
            }
        }
    }
    assert!(scanned > 250, "only {scanned} non-test files were read");
    let shown: Vec<&str> = violations.iter().take(80).map(String::as_str).collect();
    assert!(
        violations.is_empty(),
        "{} line(s) (first {}):\n{}",
        violations.len(),
        shown.len(),
        shown.join("\n")
    );
}

/// The root files of every program the terminal crates build: a `src/main.rs`,
/// a file of `src/bin/`, an example (`examples/<name>.rs`, which Cargo finds
/// by itself) and each `path` a `[[bin]]` of a manifest declares (the fixture
/// actors under `tests/fixtures/actors`).
fn is_binary_root(relative: &str, declared: &[String]) -> bool {
    relative.ends_with("/src/main.rs")
        || relative
            .rsplit_once('/')
            .is_some_and(|(dir, _)| dir.ends_with("/src/bin") || dir.ends_with("/examples"))
        || declared.iter().any(|path| path == relative)
}

/// The `path = "..."` of each `[[bin]]` of a manifest, relative to the root.
fn declared_binary_paths(crate_dir: &str, manifest: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut in_bin = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_bin = line == "[[bin]]";
            continue;
        }
        let Some(path) = line
            .strip_prefix("path = \"")
            .and_then(|rest| rest.strip_suffix('"'))
        else {
            continue;
        };
        if in_bin {
            paths.push(format!("{crate_dir}/{path}"));
        }
    }
    paths
}

/// Why `text`, the root of a program, does not enter the process first; `None`
/// when its `fn main` starts with `identity::enter_process()`.
fn main_not_entering_the_process(relative: &str, text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(main_at) = lines.iter().position(|line| line.starts_with("fn main(")) else {
        return Some(format!(
            "{relative}: no plain `fn main` at the start of a line"
        ));
    };
    let first_statement = lines[main_at + 1..]
        .iter()
        .map(|line| line.trim())
        .find(|line| !line.is_empty() && !line.starts_with("//"))
        .unwrap_or("");
    let call = first_statement
        .strip_prefix("let removed = ")
        .unwrap_or(first_statement);
    if call == "rsi_common::identity::enter_process();" || call == "identity::enter_process();" {
        return None;
    }
    Some(format!(
        "{relative}: the first statement of `main` is `{first_statement}`"
    ))
}

#[test]
fn every_binary_of_the_terminal_crates_enters_the_process_first() {
    let root = Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels above this crate")
        .to_path_buf();
    let mut declared = Vec::new();
    for crate_dir in ["crates/rsi", "crates/rsi-tui-base"] {
        let manifest = std::fs::read_to_string(root.join(crate_dir).join("Cargo.toml"))
            .expect("read the manifest");
        declared.extend(declared_binary_paths(crate_dir, &manifest));
    }
    let mut binaries = Vec::new();
    let mut wrong = Vec::new();
    for (relative, text) in sources() {
        if !is_binary_root(&relative, &declared) {
            continue;
        }
        binaries.push(relative.clone());
        wrong.extend(main_not_entering_the_process(&relative, &text));
    }
    assert!(!binaries.is_empty(), "no binary root found");
    // The widened rule reaches the three fixture actors and the three examples.
    let fixtures = binaries
        .iter()
        .filter(|path| path.contains("/tests/fixtures/actors/"))
        .count();
    let examples = binaries
        .iter()
        .filter(|path| path.contains("/examples/"))
        .count();
    assert!(
        fixtures >= 3 && examples >= 3,
        "{fixtures} fixture actors and {examples} examples were read: {binaries:?}"
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Each widened part of the rule against a planted root it must catch.
#[test]
fn the_binary_rule_reaches_fixtures_and_examples_and_catches_a_late_entry() {
    let manifest = "[package]\nname = \"x\"\npath = \"not-a-bin.rs\"\n\n[[bin]]\nname = \"a\"\npath = \"tests/fixtures/actors/a.rs\"\n\n[[bin]]\nname = \"b\"\npath = \"src/b.rs\"\n\n[lib]\npath = \"src/lib.rs\"\n";
    let declared = declared_binary_paths("crates/x", manifest);
    assert_eq!(
        declared,
        vec!["crates/x/tests/fixtures/actors/a.rs", "crates/x/src/b.rs"]
    );
    for root in [
        "crates/x/src/main.rs",
        "crates/x/src/bin/tool.rs",
        "crates/x/examples/demo.rs",
        "crates/x/tests/fixtures/actors/a.rs",
    ] {
        assert!(is_binary_root(root, &declared), "{root}");
    }
    for module in [
        "crates/x/tests/fixtures/actors/common.rs",
        "crates/x/src/lib.rs",
        "crates/x/examples/demo/helper.rs",
    ] {
        assert!(!is_binary_root(module, &declared), "{module}");
    }
    let first = "fn main() {\n    rsi_common::identity::enter_process();\n    run();\n}\n";
    assert_eq!(main_not_entering_the_process("a.rs", first), None);
    let late = "fn main() {\n    run();\n    rsi_common::identity::enter_process();\n}\n";
    assert!(main_not_entering_the_process("a.rs", late).is_some());
    assert!(main_not_entering_the_process("a.rs", "fn other() {}\n").is_some());
}

/// B: the user's home directory is read by production code of the terminal
/// only to expand `~/` in a path the operator typed, to shorten one for display
/// or to find the cloud profile files `report_issue` redacts. No state path is
/// built from it (state goes through `identity::home()`); this is the list.
#[test]
fn the_user_home_directory_is_used_only_for_the_operators_own_paths() {
    let expected: &[&str] = &[
        "crates/rsi/src/action_handler/overlay.rs",
        "crates/rsi/src/event.rs",
        "crates/rsi/src/overlay/project_form.rs",
        "crates/rsi/src/report_issue.rs",
        "crates/rsi/src/ui/overlay/project_picker.rs",
        "crates/rsi/src/ui/overlay/prompt.rs",
        "crates/rsi/src/ui/session.rs",
    ];
    let declared: Vec<Declaration> = sources()
        .iter()
        .flat_map(|(relative, text)| declarations(relative, text))
        .collect();
    let mut found = Vec::new();
    for (relative, text) in sources() {
        if is_test_tree(&relative)
            || (named_like_a_test(&relative) && declared_test_only(&relative, &declared, 0))
        {
            continue;
        }
        let (lines, _) = production_lines(&text);
        if lines
            .iter()
            .any(|(_, line)| !is_comment(line) && line.contains("dirs::home_dir()"))
        {
            found.push(relative);
        }
    }
    assert_eq!(found, expected);
}

/// B: the supervisor's published restart file the daemon-down banner reads is
/// a file inside the seed home, not a file of another installation.
#[test]
fn the_supervisor_restart_file_is_read_inside_the_seed_home() {
    let path = rsi_common::supervisor_restarts::default_path();
    assert!(
        path.starts_with(rsi_common::identity::home()),
        "{} is not inside {}",
        path.display(),
        rsi_common::identity::home().display()
    );
}

/// E: no test or test helper of the two crates (the e2e harness and its
/// fixtures included) exports a variable of the old harness to a child, and
/// none sets or removes a variable in its own process.
#[test]
fn no_test_helper_exports_an_old_variable_or_edits_the_process_environment() {
    let own = "crates/rsi/src/seed_names_scan_tests.rs";
    let rules = rules();
    let old_env = rules
        .iter()
        .find(|rule| rule.name == "old_env")
        .expect("the old_env rule");
    let edit_calls = [concat!("set", "_var("), concat!("remove", "_var(")];
    let export_calls = [".env(", ".env_remove("];
    let mut wrong = Vec::new();
    let mut scanned = 0_usize;
    for (relative, text) in sources() {
        if relative == own {
            continue;
        }
        scanned += 1;
        for call in edit_calls {
            if text.contains(call) {
                wrong.push(format!("{relative}: calls `{call}`"));
            }
        }
        for call in export_calls {
            for (at, _) in text.match_indices(call) {
                let rest = &text[at + call.len()..];
                let name_end = rest.find([',', ')']).unwrap_or(rest.len());
                let name = rest[..name_end].trim();
                if (old_env.hit)(name) {
                    wrong.push(format!("{relative}: `{call}{name}`"));
                }
            }
        }
    }
    assert!(scanned > 300, "only {scanned} files were read");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// E: no source of the two crates names a fallback socket of the old harness
/// (`/tmp/<old name>-daemon.sock`, `~/<old home>/daemon.sock`); the socket is
/// `identity::resolve_socket_path()` and the client's default is that value
/// (`rsi-tui-base`: `the_default_socket_is_the_one_the_identity_module_resolves`).
#[test]
fn no_source_names_a_fallback_socket_and_the_resolved_socket_is_the_named_one_or_the_seed_homes() {
    let fallbacks = [
        old(&["rsi", "-daemon.sock"]),
        old(&[".r", "si/daemon.sock"]),
        old(&["/tmp/r", "si-daemon"]),
    ];
    let own = "crates/rsi/src/seed_names_scan_tests.rs";
    for (relative, text) in sources() {
        if relative == own || is_test_tree(&relative) {
            continue;
        }
        let (lines, _) = production_lines(&text);
        for (number, line) in lines {
            for fallback in &fallbacks {
                assert!(
                    !line.contains(fallback.as_str()),
                    "{relative}:{number} names the fallback `{fallback}`"
                );
            }
        }
    }
    let socket = rsi_common::identity::resolve_socket_path();
    let named = std::env::var_os(rsi_common::identity::ENV_DAEMON_SOCKET_PATH)
        .or_else(|| std::env::var_os(rsi_common::identity::ENV_SOCKET))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let expected = named.unwrap_or_else(|| {
        rsi_common::identity::home().join(rsi_common::identity::SOCKET_FILENAME)
    });
    assert_eq!(socket, expected);
}

/// #1380 step 7: the terminal's one binary is named by `identity::CLI_BINARY`.
/// The manifest's `[[bin]]` that builds `src/main.rs` carries that name, and
/// the usage and refusal texts of its subcommands spell the same name (they
/// are constants, so the name is a literal in them and is pinned here).
#[test]
fn the_terminal_binary_is_named_by_the_identity_module() {
    let bin = rsi_common::identity::CLI_BINARY;
    let root = Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("the workspace root is two levels above this crate")
        .to_path_buf();
    let manifest = std::fs::read_to_string(root.join("crates/rsi/Cargo.toml")).expect("manifest");
    let mut name = None;
    let mut built = None;
    for line in manifest.lines() {
        if let Some(value) = line.strip_prefix("name = ") {
            name = Some(value.trim_matches('"').to_string());
        }
        if line.trim() == "path = \"src/main.rs\"" {
            built = name.clone();
        }
    }
    assert_eq!(built.as_deref(), Some(bin), "the [[bin]] of src/main.rs");

    let texts = [
        ("portable_cli::USAGE", crate::portable_cli::USAGE),
        ("export_scan::USAGE", crate::export_scan::USAGE),
        ("report_issue::USAGE", crate::report_issue::USAGE),
        (
            "resolve_review_thread::USAGE",
            crate::resolve_review_thread::USAGE,
        ),
        ("todo_run::NO_TTY_REFUSAL", crate::todo_run::NO_TTY_REFUSAL),
        (
            "todo_run::AGENT_RUN_REFUSAL",
            crate::todo_run::AGENT_RUN_REFUSAL,
        ),
        (
            "todo_run::WINDOWS_REFUSAL",
            crate::todo_run::WINDOWS_REFUSAL,
        ),
    ];
    let old = ["rsi", " "].concat();
    for (label, text) in texts {
        assert!(text.contains(&format!("{bin} ")), "{label} names `{bin}`");
        assert!(!text.contains(&old), "{label} names the old program");
    }
}
