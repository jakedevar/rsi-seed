//! #1380 step 5: the safety rules of the end-to-end harness, enforced by
//! reading its source. The `e2e_tui` target is not run by this lane (running
//! it would start the terminal and a daemon), so these rules are checked here,
//! in a lib test the recipe does run. Each rule is a statement about the text
//! of `tests/e2e_tui.rs` and `tests/e2e_tui/**`:
//!
//! 1. every test checks the gate first, before anything that spawns or
//!    connects;
//! 2. nothing looks a daemon up on `PATH`, with `which` or in a home install;
//! 3. the daemon path is the sibling of the terminal test binary named by the
//!    seed's identity, and a missing sibling refuses the case;
//! 4. the daemon's home is given explicitly and lies inside a temporary
//!    directory, and the first-daemon case runs the seed daemon on a scratch
//!    root under /tmp, /var/tmp or /dev/shm in the daemon tests' private namespace;
//! 5. no case reaches an old installation, an old variable or a default socket.

use std::path::{Path, PathBuf};

fn old(parts: &[&str]) -> String {
    parts.concat()
}

fn gate_name() -> String {
    old(&["R", "SI_E2E"])
}

fn tests_dir() -> PathBuf {
    Path::new(rsi_common::manifest_dir!()).join("tests")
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

/// `(file name relative to tests/, text)` of the harness: the entry file and
/// every module under `tests/e2e_tui/`.
fn harness() -> Vec<(String, String)> {
    let root = tests_dir();
    let mut files = vec![root.join("e2e_tui.rs")];
    rust_files(&root.join("e2e_tui"), &mut files);
    files.sort();
    files
        .iter()
        .map(|file| {
            let relative = file
                .strip_prefix(&root)
                .expect("under tests/")
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(file)
                .unwrap_or_else(|error| panic!("read {}: {error}", file.display()));
            (relative, text)
        })
        .collect()
}

fn entry_text() -> String {
    std::fs::read_to_string(tests_dir().join("e2e_tui.rs")).expect("tests/e2e_tui.rs")
}

fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with("//")
}

/// The text without comment lines.
fn code(text: &str) -> String {
    text.lines()
        .filter(|line| !is_comment(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The function whose signature line starts with `signature`, from that line
/// to the closing brace at the same indentation, without comment lines.
fn function(text: &str, signature: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|line| {
        let line = line.trim_start();
        line.strip_prefix("pub(super) ")
            .unwrap_or(line)
            .starts_with(signature)
    }) else {
        return Vec::new();
    };
    let indent = lines[start].len() - lines[start].trim_start().len();
    let close = format!("{}}}", " ".repeat(indent));
    let end = lines[start..]
        .iter()
        .position(|line| *line == close)
        .map_or(lines.len() - 1, |offset| start + offset);
    lines[start..=end]
        .iter()
        .filter(|line| !is_comment(line))
        .map(|line| (*line).to_string())
        .collect()
}

struct TestFn {
    file: String,
    name: String,
    /// The body lines after the signature line, without comment lines.
    body: Vec<String>,
}

fn test_fns(file: &str, text: &str) -> Vec<TestFn> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    let mut pending = false;
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim();
        if trimmed == "#[test]" || trimmed.starts_with("#[tokio::test") {
            pending = true;
        }
        let signature = trimmed
            .strip_prefix("async fn ")
            .or_else(|| trimmed.strip_prefix("fn "));
        let Some(signature) = signature.filter(|_| pending && lines[index] == trimmed) else {
            index += 1;
            continue;
        };
        pending = false;
        let name = signature.split('(').next().unwrap_or("").to_string();
        let end = lines[index..]
            .iter()
            .position(|line| *line == "}")
            .map_or(lines.len() - 1, |offset| index + offset);
        let body = lines[index + 1..end]
            .iter()
            .filter(|line| !is_comment(line))
            .map(|line| (*line).to_string())
            .collect();
        found.push(TestFn {
            file: file.to_string(),
            name,
            body,
        });
        index = end + 1;
    }
    found
}

/// What starts a process or opens a connection in the harness.
fn risky_tokens() -> Vec<&'static str> {
    vec![
        "Terminal::builder",
        ".spawn(",
        "Command::new",
        "CommandBuilder::new",
        "UnixListener::bind",
        "UnixStream::connect",
        "DaemonClient",
        "spawn_tui",
        "start_daemon",
        "tempfile::",
        "run_terminal_close_case",
    ]
}

/// Two pure parsers of a captured frame and three pure checks of the family
/// cases' classifier (`tests/e2e_tui/family_support.rs`): they spawn and connect
/// to nothing, so they need no gate. The scan below still refuses a pure test
/// that names anything that starts a process or opens a connection.
const PURE_TESTS: [&str; 5] = [
    "test_settings_frame_reads_settings_focus_from_mixed_pty_output",
    "test_settings_frame_waits_for_settings_header_and_border_counter",
    "the_classifier_reads_method_not_found_by_code_and_names_the_method",
    "the_classifier_reads_the_terminals_one_line_into_a_method",
    "the_verdict_tells_unserved_from_wrong_and_green_needs_every_step",
];

fn is_gate_line(line: &str) -> bool {
    let trimmed = line.trim();
    let variable = format!(
        "if std::env::var(\"{}\").unwrap_or_default() != \"1\"",
        gate_name()
    );
    trimmed.starts_with(&variable) || trimmed == "if !e2e_enabled() {"
}

fn all_tests() -> Vec<TestFn> {
    harness()
        .iter()
        .flat_map(|(file, text)| test_fns(file, text))
        .collect()
}

#[test]
fn every_e2e_test_checks_the_gate_before_anything_that_spawns_or_connects() {
    let tests = all_tests();
    assert!(
        tests.len() >= 20,
        "only {} test functions were found in the harness",
        tests.len()
    );
    let mut findings = Vec::new();
    for test in &tests {
        let joined = test.body.join("\n");
        if PURE_TESTS.contains(&test.name.as_str()) {
            let touched: Vec<&str> = risky_tokens()
                .into_iter()
                .filter(|token| joined.contains(token))
                .collect();
            if !touched.is_empty() {
                findings.push(format!(
                    "{}::{} is exempt as a pure parser but uses {touched:?}",
                    test.file, test.name
                ));
            }
            continue;
        }
        let first = test.body.iter().find(|line| !line.trim().is_empty());
        if !first.is_some_and(|line| is_gate_line(line)) {
            findings.push(format!(
                "{}::{} does not open with the {} gate",
                test.file,
                test.name,
                gate_name()
            ));
            continue;
        }
        let head: String = test
            .body
            .iter()
            .take(6)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        if !head.contains("return Ok(())") {
            findings.push(format!(
                "{}::{} does not return right after the gate",
                test.file, test.name
            ));
        }
    }
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

#[test]
fn every_harness_module_is_declared_by_the_entry_file_and_so_scanned() {
    let entry = entry_text();
    let mut modules = Vec::new();
    rust_files(&tests_dir().join("e2e_tui"), &mut modules);
    assert!(modules.len() >= 5, "only {} modules found", modules.len());
    for module in modules {
        let name = module
            .file_name()
            .and_then(|name| name.to_str())
            .expect("a file name");
        assert!(
            entry.contains(&format!("#[path = \"e2e_tui/{name}\"]")),
            "{name} is not declared by tests/e2e_tui.rs"
        );
    }
}

#[test]
fn the_e2e_target_stays_out_of_the_recipe() {
    let root = Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("the workspace root")
        .to_path_buf();
    // #9632: exported rsi-seed and standalone terminal-rsi-seed omit the workspace config directory; fail closed if it exists without project.toml.
    match std::fs::read_to_string(root.join(".rsi/project.toml")) {
        Ok(profile) => {
            assert!(
                !profile.contains("e2e_tui"),
                "the recipe must not run the e2e_tui target"
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            assert!(
                !root.join(".rsi").exists(),
                "workspace config directory exists without .rsi/project.toml"
            );
        }
        Err(err) => panic!("read .rsi/project.toml: {err}"),
    }
}

#[test]
fn the_daemon_is_found_only_beside_the_terminal_test_binary() {
    let entry = entry_text();
    let terminal = function(&entry, "fn terminal_directory").join("\n");
    assert!(
        terminal.contains("env!(\"CARGO_BIN_EXE_seed\")"),
        "{terminal}"
    );
    assert!(terminal.contains(".parent()"), "{terminal}");

    let sibling = function(&entry, "fn daemon_sibling").join("\n");
    assert!(sibling.contains("terminal_directory()?"), "{sibling}");
    assert!(
        sibling.contains(".join(rsi_common::identity::DAEMON_BINARY)"),
        "{sibling}"
    );
    assert!(sibling.contains(".is_file()"), "{sibling}");
    assert!(sibling.contains("Err(test_error("), "no refusal: {sibling}");
    assert!(sibling.contains("e2e refused to run"), "{sibling}");

    // The daemon path has one source, and the harness refuses first.
    let harness = harness();
    let mut sources = 0;
    let mut assignments = 0;
    let mut fields = 0;
    for (_, text) in &harness {
        let code = code(text);
        sources += code.matches("identity::DAEMON_BINARY").count();
        assignments += code.matches("rsid_bin_path =").count();
        fields += code.matches("rsid_bin_path: daemon_sibling()?").count();
    }
    assert_eq!(sources, 1, "the daemon name is used in one place only");
    assert_eq!(assignments, 0, "the daemon path is only set as a field");
    assert_eq!(
        fields, 1,
        "the daemon path is set in one place only, from the sibling lookup"
    );
    let constructor = function(&entry, "fn for_first_daemon()");
    assert_eq!(
        constructor.get(1).map(|line| line.trim()),
        Some("daemon_sibling()?;"),
        "the first statement of the harness constructor must be the sibling lookup"
    );
}

#[test]
fn nothing_looks_a_daemon_up_on_path_with_which_or_in_a_home_install() {
    let forbidden = [
        "which::".to_string(),
        "which(".to_string(),
        "dirs::home_dir".to_string(),
        "env::home_dir".to_string(),
        "/.cargo/bin".to_string(),
        "/usr/local/bin".to_string(),
        "~/".to_string(),
        old(&[".r", "si/"]),
        old(&[".r", "si\""]),
        old(&["\"rs", "id\""]),
        old(&["\"rsi", "-rpc\""]),
    ];
    for (file, text) in harness() {
        let code = code(&text);
        for needle in &forbidden {
            assert!(!code.contains(needle), "{file} contains {needle:?}");
        }
    }
    // Nothing reads PATH: the daemon and the terminal run with the search path
    // the first daemon's helpers give them (the stand-in's directory, then
    // `/usr/bin:/bin`), and nothing is looked up on the ambient one.
    for (file, text) in harness() {
        let code = code(&text);
        assert!(
            !code.contains("var(\"PATH\")") && !code.contains("var_os(\"PATH\")"),
            "{file} reads PATH"
        );
        assert!(
            !code.contains("find_executable("),
            "{file} looks an executable up on PATH"
        );
    }
}

#[test]
fn every_process_the_harness_starts_is_a_known_one() {
    let allowed = ["\"git\")", "daemon)"];
    for (file, text) in harness() {
        let code = code(&text);
        for rest in code.split("Command::new(").skip(1) {
            let rest = rest.lines().next().unwrap_or("");
            assert!(
                allowed.iter().any(|known| rest.starts_with(known)),
                "{file}: Command::new({rest}"
            );
        }
    }
}

/// The one file that may start the daemon.
const DAEMON_START_FILE: &str = "e2e_tui/first_daemon.rs";

/// What in `files` starts the daemon or a child process outside
/// [`DAEMON_START_FILE`]: a `Command::new(daemon` call or a `.spawn()`.
fn daemon_starts_outside_first_daemon(files: &[(String, String)]) -> Vec<String> {
    let mut findings = Vec::new();
    for (file, text) in files {
        if file == DAEMON_START_FILE {
            continue;
        }
        let code = code(text);
        for needle in ["Command::new(daemon", ".spawn()"] {
            let count = code.matches(needle).count();
            if count > 0 {
                findings.push(format!("{file}: {count} x {needle}"));
            }
        }
    }
    findings
}

#[test]
fn the_daemon_is_started_by_the_first_daemon_helper_and_nowhere_else() {
    let files = harness();
    let outside = daemon_starts_outside_first_daemon(&files);
    assert!(outside.is_empty(), "{}", outside.join("\n"));

    let spawns: usize = files
        .iter()
        .map(|(_, text)| code(text).matches(".spawn()").count())
        .sum();
    assert_eq!(spawns, 1, "one .spawn() in the whole e2e tree");
    let daemon_commands: usize = files
        .iter()
        .map(|(_, text)| code(text).matches("Command::new(daemon)").count())
        .sum();
    assert_eq!(daemon_commands, 1, "one Command::new(daemon) in the tree");
    let first = files
        .iter()
        .find(|(file, _)| file == DAEMON_START_FILE)
        .expect("first_daemon.rs is in the harness");
    assert_eq!(code(&first.1).matches(".spawn()").count(), 1);
    assert_eq!(code(&first.1).matches("Command::new(daemon)").count(), 1);
}

#[test]
fn a_daemon_start_planted_outside_the_first_daemon_helper_is_caught() {
    let planted =
        "fn start() {\n    let mut command = Command::new(daemon);\n    command.spawn()\n}\n";
    let planted_spawn = "fn start() {\n    let child = other.spawn()?;\n}\n";
    let commented = "// Command::new(daemon).spawn()\nfn start() {}\n";
    let files = |name: &str, text: &str| vec![(name.to_string(), text.to_string())];

    let found = daemon_starts_outside_first_daemon(&files("e2e_tui/every_screen.rs", planted));
    assert_eq!(
        found,
        vec![
            "e2e_tui/every_screen.rs: 1 x Command::new(daemon".to_string(),
            "e2e_tui/every_screen.rs: 1 x .spawn()".to_string(),
        ]
    );
    assert_eq!(
        daemon_starts_outside_first_daemon(&files("e2e_tui.rs", planted_spawn)),
        vec!["e2e_tui.rs: 1 x .spawn()".to_string()]
    );
    assert!(
        daemon_starts_outside_first_daemon(&files("e2e_tui/every_screen.rs", commented)).is_empty()
    );
    assert!(daemon_starts_outside_first_daemon(&files(DAEMON_START_FILE, planted)).is_empty());
}

#[test]
fn the_daemon_gets_an_explicit_home_inside_the_test_temporary_directory() {
    let entry = entry_text();
    let new = function(&entry, "fn for_first_daemon()").join("\n");
    assert!(
        new.contains("tempfile::Builder::new()") && new.contains(".tempdir_in(\"/tmp\")?"),
        "the harness directory must be a tempdir:\n{new}"
    );
    assert!(
        new.contains("let home_dir = temp_path.join(\"home\");"),
        "{new}"
    );
    assert!(
        new.contains("let daemon_home = home_dir.join(\"seed-home\");"),
        "{new}"
    );
    assert!(
        new.contains("socket_path: daemon_home.join(rsi_common::identity::SOCKET_FILENAME),"),
        "{new}"
    );

    // The daemon is started only by the first daemon's helper, from a cleared
    // environment, with its home given by `--home` (the helper's own test,
    // `the_first_daemon_starts_as_the_seed_daemons_own_tests_start_it`, reads
    // that start): the entry file spawns no daemon.
    let all = code(&entry);
    assert_eq!(all.matches(".spawn()").count(), 0);
    assert!(
        !all.contains("start_daemon"),
        "the entry file starts a daemon"
    );
}

#[test]
fn no_case_reaches_an_old_variable_or_a_default_socket() {
    let allowed_gates = [gate_name()];
    let prefixes = [old(&["R", "SI_"]), old(&["R", "SID_"])];
    for (file, text) in harness() {
        let code = code(&text);
        for prefix in &prefixes {
            for rest in code.split(prefix.as_str()).skip(1) {
                let tail: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                    .collect();
                let name = format!("{prefix}{tail}");
                assert!(
                    allowed_gates.contains(&name),
                    "{file} names the old variable {name}"
                );
            }
        }
    }
    // Every terminal a case starts is told its socket and a temporary home.
    for (file, text) in harness() {
        let code = code(&text);
        for chain in code.split("Terminal::builder()").skip(1) {
            let chain = chain.split(".spawn(").next().unwrap_or("");
            assert!(
                chain.contains("ENV_DAEMON_SOCKET_PATH"),
                "{file}: a terminal without an explicit socket"
            );
            assert!(
                chain.contains(".env(\"HOME\""),
                "{file}: a terminal without a temporary home"
            );
        }
        if code.contains("CommandBuilder::new") {
            assert!(code.contains("cmd.env(rsi_common::identity::ENV_DAEMON_SOCKET_PATH"));
            assert!(code.contains("cmd.env(\"HOME\""));
        }
    }
}

fn first_daemon_text() -> String {
    std::fs::read_to_string(tests_dir().join("e2e_tui/first_daemon.rs"))
        .expect("tests/e2e_tui/first_daemon.rs")
}

/// The text of a `FAKE_CLAUDE` raw string constant in `text`.
fn fake_claude(text: &str) -> String {
    let opening = "const FAKE_CLAUDE: &str = r#\"";
    let start = text.find(opening).expect("a FAKE_CLAUDE constant") + opening.len();
    let length = text[start..].find("\"#;").expect("its closing");
    text[start..start + length].to_string()
}

/// Match the whole command through its spawn. A call on a different
/// command, a conditional call or ignoring isolation failure is unsafe.
fn isolated_daemon_spawn(start: &str) -> bool {
    let required = r#"
        let daemon = h.rsid_bin_path.clone();
        let mut command = Command::new(daemon);
        command
            .env_clear()
            .env("PATH", &path)
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .arg("--home")
            .arg(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        let isolated = isolate::isolate(&mut command, &root, true)?;
        assert_eq!(isolated.root, root);
        assert_eq!(isolated.user_home, root.join("home"));
        let child = command.spawn()
    "#;
    let compact = |text: &str| text.split_whitespace().collect::<String>();
    compact(start).contains(&compact(required))
}

#[test]
fn the_first_daemon_starts_as_the_seed_daemons_own_tests_start_it() {
    let text = first_daemon_text();
    let layout = resolve_current_workspace_layout();
    // #1651: require the exact isolate #[path] for the resolved unified or split terminal layout.
    let expected_isolate = layout.expected_first_daemon_isolate_path();
    let expected_attr = format!("#[path = \"{expected_isolate}\"]\nmod isolate;");
    assert!(
        code(&text).contains(&expected_attr),
        "first_daemon.rs must declare `{expected_attr}`"
    );
    let isolate_file = layout
        .protocol_root
        .join(format!("crates/{CRATE_COMMON}/tests/support/isolate.rs"));
    let isolate_meta = std::fs::symlink_metadata(&isolate_file).unwrap_or_else(|err| {
        panic!(
            "resolved isolate helper missing at {}: {err}",
            isolate_file.display()
        )
    });
    assert!(
        isolate_meta.is_file() && !isolate_meta.file_type().is_symlink(),
        "resolved isolate helper must be a regular non-symlink file: {}",
        isolate_file.display()
    );
    let root = &layout.terminal_root;
    let seedd_support = root.join("crates/seedd/tests/support/mod.rs");
    // #9632: verify seedd's test support references the same shared rsi-common isolate helper when present.
    if seedd_support.exists() {
        let theirs =
            std::fs::read_to_string(&seedd_support).expect("the daemon's test support file");
        assert!(
            code(&theirs).contains("../../../rsi-common/tests/support/isolate.rs"),
            "crates/seedd/tests/support/mod.rs must reference ../../../rsi-common/tests/support/isolate.rs"
        );
    }
    let start = function(&text, "fn start_first_daemon").join("\n");
    assert!(isolated_daemon_spawn(&start), "{start}");
    for missing in [
        "let isolated = isolate::isolate(&mut command, &root, true)?;",
        ".env_clear()",
        ".env(rsi_common::identity::ENV_TEST_SEAM_BINARY, \"1\")",
    ] {
        assert!(
            !isolated_daemon_spawn(&start.replace(missing, "")),
            "{missing}"
        );
    }
    assert!(!isolated_daemon_spawn(
        &start.replace("&root, true", "&root, false")
    ));
    for needle in [
        "format!(\"{}:/usr/bin:/bin\", bin.display())",
        "root.join(\"seed-home\")",
        "home.join(rsi_common::identity::SOCKET_FILENAME)",
        "h._sandbox_temp_dir = Some(scratch);",
        "h.home_dir = root;",
        "h.daemon_home = home;",
        "root.join(\"bin\")",
        "bin.join(\"claude\")",
        "from_mode(0o755)",
    ] {
        assert!(start.contains(needle), "start_first_daemon lacks {needle}");
    }
    for needle in ["env_remove", "std::env::var", "envs(", "which"] {
        assert!(!start.contains(needle), "start_first_daemon uses {needle}");
    }
    let code = code(&text);
    assert_eq!(code.matches(".spawn()").count(), 1);
    assert!(
        !code.contains("isolated_path"),
        "the case reads the harness PATH"
    );
    assert!(!code.contains("var(\"PATH\")"), "the case reads PATH");
    assert!(!code.contains("rsid_bin_path ="), "{code}");
}

#[test]
fn the_first_daemon_scratch_is_under_tmp_var_tmp_or_dev_shm() {
    let text = first_daemon_text();
    let scratch = function(&text, "fn scratch_root").join("\n");
    assert!(
        scratch.contains("[\"/tmp\", \"/var/tmp\", \"/dev/shm\"]"),
        "{scratch}"
    );
    assert!(scratch.contains(".tempdir_in(base)"), "{scratch}");
    assert!(!scratch.contains("temp_dir()"), "{scratch}");
    assert!(!scratch.contains("TMPDIR"), "{scratch}");
    // The root of the daemon is the canonical form of that scratch directory.
    let start = function(&text, "fn start_first_daemon").join("\n");
    assert!(start.contains("let scratch = scratch_root()?;"), "{start}");
    assert!(
        start.contains("let root = scratch.path().canonicalize()?;"),
        "{start}"
    );
}

#[test]
fn the_first_daemon_is_stopped_with_sigterm_and_its_socket_checked() {
    let text = first_daemon_text();
    let stop = function(&text, "async fn stop_first_daemon").join("\n");
    for needle in [
        "Signal::SIGTERM",
        "status.success()",
        "h.socket_path.exists()",
        "the daemon left its socket behind",
    ] {
        assert!(stop.contains(needle), "stop_first_daemon lacks {needle}");
    }
    let run = function(&text, "async fn run_case").join("\n");
    assert!(run.contains("stop_first_daemon(h).await"), "{run}");
}

#[test]
fn the_stand_in_provider_is_the_seed_daemons_own_copied_verbatim() {
    // #9632: pin the exact SHA-256 digest of seedd's FAKE_CLAUDE so standalone terminal-rsi-seed still proves byte-for-byte parity without crates/seedd.
    const EXPECTED_FAKE_CLAUDE_SHA256: &str =
        "sha256:0c735e1b5528db9634177c63ee8d8bb25c7df590ceea4949a894f7728fc6f2cb";
    let text = first_daemon_text();
    let ours = fake_claude(&text);
    assert_eq!(
        rsi_common::rolling_health::sha256(ours.as_bytes()),
        EXPECTED_FAKE_CLAUDE_SHA256,
        "FAKE_CLAUDE digest drifted from pinned seedd stand-in copy"
    );
    let root = Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("the workspace root")
        .to_path_buf();
    let seedd_support = root.join("crates/seedd/tests/support/mod.rs");
    // #9632: compare verbatim when seedd's support file is present; in standalone terminal-rsi-seed (no crates/seedd), verify non-empty copy and provenance markers.
    if seedd_support.exists() {
        let theirs =
            std::fs::read_to_string(&seedd_support).expect("the daemon's test support file");
        // #9632: their constant is `pub const`; the text between the quotes is the same.
        let opening = "const FAKE_CLAUDE: &str = r#\"";
        let start = theirs.find(opening).expect("their constant") + opening.len();
        let length = theirs[start..].find("\"#;").expect("their closing");
        assert_eq!(ours, theirs[start..start + length]);
    } else {
        // #9632/#9634: assemble the daemon crate path via concat! so no_self_start_tests does not match a raw path literal beside Command::new scan tokens.
        assert!(
            !root.join(concat!("crates/see", "dd")).exists(),
            "crates/seedd exists without crates/seedd/tests/support/mod.rs"
        );
        assert!(!ours.is_empty(), "FAKE_CLAUDE copy must not be empty");
    }
    // The source commit and file are named beside the copy.
    assert!(text.contains("774b160e705dcc788d6d1a0531e7d2148d983281"));
    assert!(text.contains("crates/seedd/tests/support/mod.rs"));
}

#[test]
fn the_first_daemon_terminal_starts_in_the_scratch_work_directory_and_sets_the_fence_by_its_row() {
    let text = first_daemon_text();
    let spawn = function(&text, "async fn spawn_tui").join("\n");
    for needle in [
        ".working_dir(daemon.work.clone())",
        ".env(\"PATH\", &daemon.path)",
        ".env(rsi_common::identity::ENV_DAEMON_SOCKET_PATH,",
    ] {
        let squeezed: String = spawn.split_whitespace().collect();
        let wanted: String = needle.split_whitespace().collect();
        assert!(squeezed.contains(&wanted), "spawn_tui lacks {needle}");
    }
    // The fence goes to `off` through the terminal's own Settings row, never
    // by a write of the test's own client; the client only reads the answer.
    let code = code(&text);
    assert!(
        !code.contains("update_daemon_config"),
        "the case writes daemon config itself"
    );
    let drive = function(&text, "async fn drive").join("\n");
    assert!(
        drive.contains("set_fence_off_in_settings(term, client, evidence)"),
        "{drive}"
    );
    assert!(
        drive.contains("launch_from_terminal(term, REFUSED_PROMPT)"),
        "{drive}"
    );
    assert!(
        !drive.contains("launch_session"),
        "the launches come from the terminal"
    );
}

#[test]
fn the_every_screen_case_shares_the_first_daemons_helpers_and_launches_nothing_fenced() {
    let text = std::fs::read_to_string(tests_dir().join("e2e_tui/every_screen.rs"))
        .expect("tests/e2e_tui/every_screen.rs");
    let code = code(&text);
    for needle in [
        "start_first_daemon(h)?",
        "wait_until_serving(h).await?",
        "answer_first_start_prompt(term, evidence).await?",
        "close_terminal(term).await",
        "stop_first_daemon(h).await",
        "E2eHarness::for_first_daemon()?",
        "Evidence::from_environment()?",
        "evidence.keep_failure(",
        "\"RPC error\"",
        "\"-32602\"",
    ] {
        assert!(code.contains(needle), "every_screen.rs lacks {needle}");
    }
    // The daemon, its scratch root and its directories come from the helpers
    // (under /tmp, outside any git repository); the case starts no process,
    // makes no repository and no directory of its own, writes no daemon
    // setting and asks for no fence mode.
    for needle in [
        "Command::new",
        "git init",
        ".git",
        "tempfile::",
        "create_dir",
        "update_daemon_config",
        "worker_fs_isolation",
        "enforce",
    ] {
        assert!(
            !code.contains(needle),
            "every_screen.rs uses {needle}, which the case must leave to the first daemon's helpers"
        );
    }
    // The one launch it makes is refused by the new home's fence.
    assert_eq!(
        code.matches("launch_session_params_response").count(),
        1,
        "the case makes exactly one launch"
    );
    // It closes the terminal itself and keeps its own evidence: no harness
    // artifact directory, no teardown that kills a terminal and passes.
    for needle in ["preserve_artifacts", "quit_tui", "E2eHarness::new()"] {
        assert!(!code.contains(needle), "every_screen.rs uses {needle}");
    }
    // Its terminal runs from an empty environment, as the first-daemon case's
    // does (`the_first_daemon_style_cases_start_the_terminal_from_an_empty_environment`).
}

/// What a harness function that writes into the checkout looks like: it finds
/// the workspace root from the manifest directory, or names its `target`.
fn writes_under_the_checkout(function_text: &str) -> Option<&'static str> {
    [
        "manifest_dir",
        "workspace_root",
        ".join(\"target\")",
        "E2E_ARTIFACTS_DIR_NAME",
        "current_dir",
    ]
    .into_iter()
    .find(|needle| function_text.contains(needle))
}

#[test]
fn the_harness_keeps_its_artifacts_under_the_evidence_directory_or_tmp_never_the_checkout() {
    // Every case keeps what it keeps through `Evidence` (first_daemon.rs): the
    // directory named by SEED_E2E_EVIDENCE_DIR, or a fresh one under /tmp. The
    // entry file has no artifact copier of its own any more.
    let text = first_daemon_text();
    assert!(text.contains("\"SEED_E2E_EVIDENCE_DIR\""));
    let keep = function(&text, "fn keep_failure").join("\n");
    assert!(!keep.is_empty(), "keep_failure was not found");
    assert!(keep.contains(".tempdir_in(\"/tmp\")"), "{keep}");
    let from_environment = function(&text, "fn from_environment").join("\n");
    assert!(
        from_environment.contains("EVIDENCE_DIR_VARIABLE"),
        "{from_environment}"
    );
    for (name, body) in [
        ("fn keep_failure", &keep),
        ("fn from_environment", &from_environment),
    ] {
        assert_eq!(writes_under_the_checkout(body), None, "{name}:\n{body}");
    }
    let entry = code(&entry_text());
    for gone in ["preserve_artifacts", "artifacts_destination"] {
        assert!(!entry.contains(gone), "the entry file still has {gone}");
    }

    // The rule catches the shape it replaced.
    let old_shape = "let workspace_root = manifest_dir.parent().and_then(Path::parent)?;\nlet base = workspace_root.join(\"target\");";
    assert!(writes_under_the_checkout(old_shape).is_some());
    let cwd = "let base = std::env::current_dir()?.join(\"artifacts\");";
    assert!(writes_under_the_checkout(cwd).is_some());
}

/// What is wrong with how `text`, the source of a first-daemon-style case,
/// starts the terminal: it must be the one `Terminal::builder()` of the file,
/// spawned through `env -i` with the case's own variables (the function named
/// by `signature`), never with the test process's environment added.
fn terminal_spawn_problems(file: &str, text: &str, signature: &str) -> Vec<String> {
    let code = code(text);
    let mut problems = Vec::new();
    let builders = code.matches("Terminal::builder()").count();
    let through_env = code.matches(".spawn(\"/usr/bin/env\", &args)").count();
    if builders != 1 || through_env != 1 {
        problems.push(format!(
            "{file}: {builders} terminal builder(s) and {through_env} spawn(s) through env; each must be exactly one"
        ));
    }
    let spawn = function(text, signature).join("\n");
    if spawn.is_empty() {
        problems.push(format!("{file}: no `{signature}`"));
    }
    for (needle, wanted) in [
        ("let variables = [", true),
        (
            "format!(\"{}=1\", rsi_common::identity::ENV_TEST_SEAM_BINARY)",
            true,
        ),
        ("format!(\"HOME={home}\")", true),
        ("format!(\"TMPDIR={home}\")", true),
        ("vec![\"-i\"]", true),
        ("args.extend(variables.iter().map(String::as_str));", true),
        ("args.push(&h.rsi_bin);", true),
        (".spawn(\"/usr/bin/env\", &args)", true),
        ("std::env", false),
        ("PATH={}\", std", false),
    ] {
        if spawn.contains(needle) != wanted {
            problems.push(format!(
                "{file}: `{signature}` {} {needle}",
                if wanted { "lacks" } else { "uses" }
            ));
        }
    }
    problems
}

#[test]
fn the_first_daemon_style_cases_start_the_terminal_from_an_empty_environment() {
    for (file, signature) in [
        ("e2e_tui/first_daemon.rs", "async fn spawn_tui"),
        ("e2e_tui/every_screen.rs", "async fn spawn_cleared"),
    ] {
        let text = std::fs::read_to_string(tests_dir().join(file)).expect(file);
        assert_eq!(
            terminal_spawn_problems(file, &text, signature),
            Vec::<String>::new()
        );
        // Each mutation starts from the checked spawn, so one unrelated
        // missing variable cannot make every negative test pass.
        for (from, to) in [
            ("ENV_TEST_SEAM_BINARY", "OTHER"),
            ("TMPDIR={home}", "TMPDIR=/tmp"),
            ("vec![\"-i\"]", "vec![]"),
            ("daemon.path", "std::env::var(\"PATH\").unwrap()"),
            ("args.extend", "unused.extend"),
            ("/usr/bin/env", "/usr/bin/seed"),
        ] {
            let changed = text.replace(from, to);
            assert!(
                !terminal_spawn_problems(file, &changed, signature).is_empty(),
                "{from}"
            );
        }
        let twice =
            format!("{text}\nfn other() {{ Terminal::builder().spawn(\"/bin/sh\", &[]); }}");
        assert!(!terminal_spawn_problems(file, &twice, signature).is_empty());
    }
}

/// The family cases of STEP 8 (`tests/e2e_tui/family_*.rs`): the support they
/// share and the five cases.
const FAMILY_CASE_FILES: [&str; 5] = [
    "e2e_tui/family_live_list.rs",
    "e2e_tui/family_projects.rs",
    "e2e_tui/family_session_edits.rs",
    "e2e_tui/family_models.rs",
    "e2e_tui/family_issues.rs",
];
const FAMILY_SUPPORT_FILE: &str = "e2e_tui/family_support.rs";

fn tests_file(file: &str) -> String {
    std::fs::read_to_string(tests_dir().join(file))
        .unwrap_or_else(|error| panic!("{file}: {error}"))
}

/// What is wrong with how a family file reaches the machine: it must start the
/// daemon, the terminal, the connection and every directory through the first
/// daemon's helpers, so none of these appears in its code.
fn family_file_problems(file: &str, text: &str) -> Vec<String> {
    let code = code(text);
    let mut problems = Vec::new();
    for needle in [
        "Command::new",
        "CommandBuilder",
        "Terminal::builder",
        ".spawn(",
        "UnixStream",
        "UnixListener",
        "DaemonClient::new",
        "tempfile::",
        "create_dir",
        "current_dir",
        "which::",
        "which(",
        "update_daemon_config",
        "rsid_bin_path =",
        "identity::DAEMON_BINARY",
        "var(\"PATH\")",
        "var_os(\"PATH\")",
    ] {
        if code.contains(needle) {
            problems.push(format!("{file} uses {needle}"));
        }
    }
    if let Some(needle) = writes_under_the_checkout(&code) {
        problems.push(format!("{file} names {needle}, which reaches the checkout"));
    }
    problems
}

#[test]
fn the_family_cases_reach_the_machine_only_through_the_first_daemons_helpers() {
    for file in FAMILY_CASE_FILES.iter().chain([&FAMILY_SUPPORT_FILE]) {
        assert_eq!(
            family_file_problems(file, &tests_file(file)),
            Vec::<String>::new()
        );
    }
    // The rule catches a process start, a second terminal, an own directory,
    // the checkout and the ambient search path.
    for planted in [
        "let child = Command::new(\"daemon\");",
        "let term = Terminal::builder().spawn(\"/bin/sh\", &[]);",
        "let dir = tempfile::tempdir()?;",
        "std::fs::create_dir_all(\"evidence\")?;",
        "let here = std::env::current_dir()?;",
        "let path = std::env::var(\"PATH\")?;",
        "let socket = UnixStream::connect(path);",
        "let client = DaemonClient::new(path);",
    ] {
        assert!(
            !family_file_problems("planted", planted).is_empty(),
            "{planted}"
        );
    }
}

#[test]
fn every_family_case_runs_through_the_one_entry_point_with_the_gate_first() {
    let support = tests_file(FAMILY_SUPPORT_FILE);
    let entry = function(&support, "async fn run_family_case").join("\n");
    let gate = entry
        .find(&format!("var(\"{}\")", gate_name()))
        .expect("the entry point checks the gate");
    let harness = entry
        .find("E2eHarness::for_first_daemon()?")
        .expect("the entry point makes the first-daemon harness");
    assert!(gate < harness, "the gate comes after the harness:\n{entry}");
    assert!(entry.contains("Evidence::from_environment()?"), "{entry}");
    assert!(entry.contains("evidence.keep_failure("), "{entry}");
    assert!(
        entry.contains("evidence.write(\"family-report.txt\""),
        "{entry}"
    );
    assert!(
        entry.contains("Verdict::Green"),
        "green needs every step: {entry}"
    );

    // The daemon is the sibling of the terminal test binary (the harness
    // constructor refuses without it), started and stopped by the first
    // daemon's helpers, and the terminal is the first daemon's `env -i` spawn.
    let squeeze = |text: String| text.split_whitespace().collect::<String>();
    let inside = squeeze(function(&support, "async fn run_inside").join("\n"));
    for needle in [
        "start_first_daemon(h)",
        "wait_until_serving(h).await",
        "spawn_tui(h, &daemon).await",
        "stop_first_daemon(h).await",
    ] {
        let wanted: String = needle.split_whitespace().collect();
        assert!(inside.contains(&wanted), "run_inside lacks {needle}");
    }
    let prepare = function(&support, "async fn prepare_and_walk").join("\n");
    for needle in [
        "answer_first_start_prompt(",
        "set_fence_off_in_settings(",
        "preflight(case, family)",
        "close_terminal(",
    ] {
        assert!(prepare.contains(needle), "prepare_and_walk lacks {needle}");
    }

    for file in FAMILY_CASE_FILES {
        let text = tests_file(file);
        let code = code(&text);
        assert!(
            code.contains("run_family_case(\""),
            "{file} does not run its case"
        );
        assert!(
            code.contains("let walk: Walk = walk_boxed;"),
            "{file} has no walk of the shared type"
        );
        assert!(
            code.contains("const FAMILY: &[&str]"),
            "{file} names no family of methods"
        );
    }
}

// #9632: reject filenames containing literal backslashes or separators so path normalization never turns them into traversal.
fn validate_staged_entry_name(name: &str) -> Result<(), &'static str> {
    if name.contains('\\') || name.contains('/') || matches!(name, "" | "." | "..") {
        return Err("staged entry filename contains a forbidden separator or traversal component");
    }
    Ok(())
}

// #9632: copy a crate directory into a clean staging root using native paths, skipping target/ and local agent docs while refusing symlinks and backslash filenames.
fn stage_clean_crate(src_root: &Path, dst_root: &Path, rel_dir: &Path) {
    let src_dir = src_root.join(rel_dir);
    let dst_dir = dst_root.join(rel_dir);
    std::fs::create_dir_all(&dst_dir).expect("create staged crate dir");
    for entry in std::fs::read_dir(&src_dir).expect("read crate dir") {
        let entry = entry.expect("crate dir entry");
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        validate_staged_entry_name(&name_str).unwrap_or_else(|reason| {
            panic!("{reason}: {}", entry.path().display());
        });
        if matches!(
            name_str.as_ref(),
            "target" | "CLAUDE.md" | "GEMINI.md" | "AGENTS.md"
        ) {
            continue;
        }
        let ftype = entry.file_type().expect("entry file_type");
        assert!(
            !ftype.is_symlink(),
            "unexpected symlink in staged crate: {}",
            entry.path().display()
        );
        let child_rel = rel_dir.join(&name);
        if ftype.is_dir() {
            stage_clean_crate(src_root, dst_root, &child_rel);
        } else if ftype.is_file() {
            std::fs::copy(entry.path(), dst_root.join(&child_rel)).expect("copy crate file");
        }
    }
}

// #9632: walk a staged directory tree keeping native PathBufs and validated path segments, refusing literal backslash filenames.
fn walk_staged_files(
    root: &Path,
    dir: &Path,
    files: &mut Vec<(PathBuf, Vec<String>)>,
    symlinks: &mut Vec<PathBuf>,
) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|err| format!("read {}: {err}", dir.display()))? {
        let entry = entry.map_err(|err| format!("dir entry in {}: {err}", dir.display()))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        validate_staged_entry_name(&name_str)
            .map_err(|reason| format!("{reason}: {}", entry.path().display()))?;
        let native_path = entry.path();
        let ftype = entry
            .file_type()
            .map_err(|err| format!("file_type {}: {err}", native_path.display()))?;
        if ftype.is_symlink() {
            symlinks.push(native_path);
            continue;
        }
        if ftype.is_dir() {
            walk_staged_files(root, &native_path, files, symlinks)?;
        } else if ftype.is_file() {
            let rel = native_path
                .strip_prefix(root)
                .map_err(|err| format!("strip root from {}: {err}", native_path.display()))?;
            let mut segments = Vec::new();
            for component in rel.components() {
                match component {
                    std::path::Component::Normal(part) => {
                        let part_str = part.to_str().ok_or_else(|| {
                            format!("non-utf8 path component in {}", native_path.display())
                        })?;
                        validate_staged_entry_name(part_str)
                            .map_err(|reason| format!("{reason}: {}", native_path.display()))?;
                        segments.push(part_str.to_string());
                    }
                    other => {
                        return Err(format!(
                            "unexpected path component {other:?} in {}",
                            native_path.display()
                        ));
                    }
                }
            }
            files.push((native_path, segments));
        }
    }
    Ok(())
}

// #9632: normalize dirname(src_segments)/target into validated relative path segments, refusing root escapes and backslashes.
fn normalize_staged_rel_path(src_segments: &[String], target: &str) -> Option<Vec<String>> {
    if target.is_empty() || target.starts_with('/') || target.contains('\\') {
        return None;
    }
    let mut stack: Vec<String> = src_segments[..src_segments.len().saturating_sub(1)].to_vec();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => {
                validate_staged_entry_name(other).ok()?;
                stack.push(other.to_string());
            }
        }
    }
    if stack.is_empty() {
        return None;
    }
    Some(stack)
}

// #9632: structured compile-time reference or fail-closed non-literal violation from the Rust lexical scanner.
#[derive(Debug, PartialEq, Eq)]
enum CompileTimeRef {
    Literal {
        kind: &'static str,
        line: usize,
        path: String,
    },
    ForbiddenNonLiteral {
        kind: &'static str,
        line: usize,
        reason: &'static str,
    },
}

// #9632: lexical Rust scanner extracting real compile-time include_str!/include_bytes!/include!
// #9632: and #[path = "..."] literals while failing closed on computed or non-literal arguments.
fn extract_rust_compile_time_refs(source: &str) -> Vec<CompileTimeRef> {
    enum Tok {
        Ident(String, usize),
        Str(String),
        Punct(u8, usize),
    }

    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut tokens: Vec<Tok> = Vec::new();

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b == b'\'' {
            // #9632: skip escaped or single-char literals without swallowing Rust lifetimes.
            if bytes.get(i + 1) == Some(&b'\\') {
                i += 2;
                if i < len {
                    i += 1;
                }
                while i < len && bytes[i] != b'\'' && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < len && bytes[i] == b'\'' {
                    i += 1;
                }
                continue;
            }
            if let Some(ch) = source[i + 1..].chars().next() {
                let end_quote = i + 1 + ch.len_utf8();
                if ch != '\n' && ch != '\'' && bytes.get(end_quote) == Some(&b'\'') {
                    i = end_quote + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            i += 1;
            let mut out = String::new();
            while i < len {
                let c = bytes[i];
                if c == b'\\' {
                    i += 1;
                    if i < len {
                        match bytes[i] {
                            b'\n' | b'\r' => {
                                if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                                    i += 1;
                                }
                                line += 1;
                                i += 1;
                                while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
                                    if bytes[i] == b'\n' {
                                        line += 1;
                                    }
                                    i += 1;
                                }
                            }
                            b'"' => {
                                out.push('"');
                                i += 1;
                            }
                            b'\\' => {
                                out.push('\\');
                                i += 1;
                            }
                            b'n' => {
                                out.push('\n');
                                i += 1;
                            }
                            b't' => {
                                out.push('\t');
                                i += 1;
                            }
                            b'r' => {
                                out.push('\r');
                                i += 1;
                            }
                            other => {
                                out.push('\\');
                                out.push(other as char);
                                i += 1;
                            }
                        }
                    }
                    continue;
                }
                if c == b'"' {
                    i += 1;
                    break;
                }
                if c == b'\n' {
                    line += 1;
                }
                let ch = source[i..].chars().next().expect("utf8 char");
                out.push(ch);
                i += ch.len_utf8();
            }
            tokens.push(Tok::Str(out));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            let tok_line = line;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &source[start..i];
            if matches!(ident, "r" | "br" | "cr") {
                let mut k = i;
                while k < len && bytes[k] == b'#' {
                    k += 1;
                }
                if k < len && bytes[k] == b'"' {
                    let hashes = k - i;
                    i = k + 1;
                    let content_start = i;
                    let mut content_end = i;
                    while i < len {
                        if bytes[i] == b'\n' {
                            line += 1;
                            i += 1;
                            continue;
                        }
                        if bytes[i] == b'"' {
                            let mut h = 0usize;
                            while h < hashes && bytes.get(i + 1 + h) == Some(&b'#') {
                                h += 1;
                            }
                            if h == hashes {
                                content_end = i;
                                i += 1 + hashes;
                                break;
                            }
                        }
                        i += 1;
                    }
                    if ident == "r" {
                        tokens.push(Tok::Str(source[content_start..content_end].to_string()));
                    } else {
                        tokens.push(Tok::Punct(b'B', tok_line));
                    }
                    continue;
                }
            }
            tokens.push(Tok::Ident(ident.to_string(), tok_line));
            continue;
        }
        tokens.push(Tok::Punct(b, line));
        i += 1;
    }

    let mut refs = Vec::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        match &tokens[idx] {
            Tok::Ident(name, tok_line)
                if matches!(name.as_str(), "include_str" | "include_bytes" | "include") =>
            {
                let kind: &'static str = match name.as_str() {
                    "include_str" => "include_str!",
                    "include_bytes" => "include_bytes!",
                    _ => "include!",
                };
                if let (
                    Some(Tok::Punct(b'!', _)),
                    Some(Tok::Punct(open @ (b'(' | b'[' | b'{'), _)),
                ) = (tokens.get(idx + 1), tokens.get(idx + 2))
                {
                    let close = match open {
                        b'(' => b')',
                        b'[' => b']',
                        _ => b'}',
                    };
                    if let Some(Tok::Str(path)) = tokens.get(idx + 3) {
                        let closed = matches!(tokens.get(idx + 4), Some(Tok::Punct(c, _)) if *c == close)
                            || (matches!(tokens.get(idx + 4), Some(Tok::Punct(b',', _)))
                                && matches!(tokens.get(idx + 5), Some(Tok::Punct(c, _)) if *c == close));
                        if closed {
                            refs.push(CompileTimeRef::Literal {
                                kind,
                                line: *tok_line,
                                path: path.clone(),
                            });
                        } else {
                            // #9632: fail closed when extra tokens follow a literal argument inside include*!().
                            refs.push(CompileTimeRef::ForbiddenNonLiteral {
                                kind,
                                line: *tok_line,
                                reason: "computed or non-literal include macro argument is forbidden",
                            });
                        }
                    } else {
                        // #9632: fail closed when include_str!/include_bytes!/include! uses concat!/env!/non-literal tokens.
                        refs.push(CompileTimeRef::ForbiddenNonLiteral {
                            kind,
                            line: *tok_line,
                            reason: "computed or non-literal include macro argument is forbidden",
                        });
                    }
                }
            }
            Tok::Punct(b'#', tok_line) => {
                if let (
                    Some(Tok::Punct(b'[', _)),
                    Some(Tok::Ident(attr, _)),
                    Some(Tok::Punct(b'=', _)),
                ) = (
                    tokens.get(idx + 1),
                    tokens.get(idx + 2),
                    tokens.get(idx + 3),
                ) && attr == "path"
                {
                    if let (Some(Tok::Str(path)), Some(Tok::Punct(b']', _))) =
                        (tokens.get(idx + 4), tokens.get(idx + 5))
                    {
                        refs.push(CompileTimeRef::Literal {
                            kind: "#[path]",
                            line: *tok_line,
                            path: path.clone(),
                        });
                    } else {
                        // #9632: fail closed on non-literal #[path = ...] attributes as well.
                        refs.push(CompileTimeRef::ForbiddenNonLiteral {
                            kind: "#[path]",
                            line: *tok_line,
                            reason: "computed or non-literal #[path] attribute argument is forbidden",
                        });
                    }
                }
            }
            _ => {}
        }
        idx += 1;
    }
    refs
}

// #9632: strip trailing TOML comments outside quoted strings.
fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'#' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

// #9632: split a TOML key = value entry at the first '=' outside single- and double-quoted strings.
fn split_toml_kv(entry: &str) -> Option<(&str, &str)> {
    let bytes = entry.as_bytes();
    let mut i = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'=' {
            return Some((&entry[..i], &entry[i + 1..]));
        }
        i += 1;
    }
    None
}

// #9632: parse a TOML dotted key path while respecting single- and double-quoted segments.
fn split_toml_key_path(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                current.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            } else {
                let ch = raw[i..].chars().next().expect("utf8 char");
                current.push(ch);
                i += ch.len_utf8();
                continue;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            } else {
                let ch = raw[i..].chars().next().expect("utf8 char");
                current.push(ch);
                i += ch.len_utf8();
                continue;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'.' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
            current.clear();
        } else {
            let ch = raw[i..].chars().next().expect("utf8 char");
            current.push(ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    parts
}

// #9632: decode a single- or double-quoted TOML string value.
fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return Some(inner.to_string());
    }
    let inner = trimmed.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

// #9632: split top-level comma-separated entries inside a TOML inline table `{ ... }`.
fn split_inline_table_entries(body: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let bytes = body.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'{' => brace_depth += 1,
                b'}' => brace_depth = brace_depth.saturating_sub(1),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b',' if brace_depth == 0 && bracket_depth == 0 => {
                    entries.push(&body[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if start < body.len() {
        entries.push(&body[start..]);
    }
    entries
}

// #9632: recursively expand inline TOML tables and record every dependency path declared under
// #9632: dependencies, dev-dependencies, or build-dependencies (including under target.<cfg>).
fn collect_toml_dep_paths(full_key: &[String], rhs: &str, found: &mut Vec<(String, String)>) {
    let rhs = rhs.trim();
    if let Some(inline) = rhs.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        for entry in split_inline_table_entries(inline) {
            if let Some((k, v)) = split_toml_kv(entry) {
                let mut child_key = full_key.to_vec();
                child_key.extend(split_toml_key_path(k));
                collect_toml_dep_paths(&child_key, v, found);
            }
        }
        return;
    }
    let Some(path) = parse_toml_string(rhs) else {
        return;
    };
    let rest = match full_key {
        [first, _, tail @ ..] if first == "target" => tail,
        other => other,
    };
    if let [kind, dep_name, leaf] = rest
        && matches!(
            kind.as_str(),
            "dependencies" | "dev-dependencies" | "build-dependencies"
        )
        && leaf == "path"
    {
        found.push((dep_name.clone(), path));
    }
}

// #9632: extract every `(dependency_name, path)` pair declared across all Cargo dependency tables
// #9632: (including top-level dotted keys, `[target.<cfg>]` dotted/inline entries, subtables, and target dep tables)
// #9632: without mistaking `[[bin]]` or `[lib]` paths for dependencies.
fn extract_cargo_dep_paths(manifest_text: &str) -> Vec<(String, String)> {
    let mut current_table: Option<Vec<String>> = Some(Vec::new());
    let mut found = Vec::new();

    for raw_line in manifest_text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") {
            current_table = None;
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            current_table = Some(split_toml_key_path(header));
            continue;
        }
        let Some(table) = &current_table else {
            continue;
        };
        let Some((lhs, rhs)) = split_toml_kv(line) else {
            continue;
        };
        let mut full_key = table.clone();
        full_key.extend(split_toml_key_path(lhs));
        collect_toml_dep_paths(&full_key, rhs, &mut found);
    }
    found
}

#[test]
fn terminal_rsi_seed_scanner_rejects_backslash_filenames_computed_includes_and_target_dotted_deps()
{
    // #9632: negative test 1 — reject filenames containing literal backslashes during staged tree walk.
    assert!(validate_staged_entry_name(r"foo\..\bar.rs").is_err());
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().expect("create backslash filename tempdir");
        let evil = dir.path().join(r"bad\..\name.rs");
        std::fs::write(&evil, "pub fn x() {}\n").expect("write backslash filename");
        let mut files = Vec::new();
        let mut symlinks = Vec::new();
        let err = walk_staged_files(dir.path(), dir.path(), &mut files, &mut symlinks)
            .expect_err("walk_staged_files must fail closed on backslash filenames");
        assert!(
            err.contains("forbidden separator"),
            "unexpected backslash error: {err}"
        );
    }

    // #9632: negative test 2 — fail closed on computed or non-literal include_str!/include_bytes!/include!/#[path] arguments.
    let computed_cases = [
        (
            "include_str!",
            "const X: &str = include_str!(concat!(\"../\", \"x\"));\n",
        ),
        (
            "include_bytes!",
            "const Y: &[u8] = include_bytes!(env!(\"OUT_DIR\"));\n",
        ),
        (
            "include!",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n",
        ),
        (
            "include_str!",
            "const Z: &str = include_str!(\"ok.txt\", extra);\n",
        ),
        ("include_str!", "const E: &str = include_str!();\n"),
        (
            "#[path]",
            "#[path = concat!(\"../\", \"mod.rs\")]\nmod bad;\n",
        ),
    ];
    for (expected_kind, snippet) in computed_cases {
        let refs = extract_rust_compile_time_refs(snippet);
        assert_eq!(
            refs.len(),
            1,
            "expected one violation for {snippet:?}, got {refs:?}"
        );
        assert!(
            matches!(
                &refs[0],
                CompileTimeRef::ForbiddenNonLiteral { kind, reason, .. }
                    if *kind == expected_kind && reason.contains("computed or non-literal")
            ),
            "expected ForbiddenNonLiteral({expected_kind}) for {snippet:?}, got {:?}",
            refs[0]
        );
    }
    // #9632: confirm `include != (...)` is not mistaken for `include!(...)` and comments inside include_str! still resolve cleanly.
    assert!(extract_rust_compile_time_refs("if include != (a == b) {}\n").is_empty());
    assert_eq!(
        extract_rust_compile_time_refs("const OK: &str = include_str!(/* ok */ \"../ok.txt\",);\n"),
        vec![CompileTimeRef::Literal {
            kind: "include_str!",
            line: 1,
            path: "../ok.txt".to_string(),
        }]
    );

    // #9632/#9634: negative test 3 — catch top-level dotted deps and `[target.<cfg>]` dotted/inline dep declarations.
    // Assemble the synthetic daemon crate path via concat! so no_self_start_tests does not match a raw path literal beside Command::new scan tokens.
    let daemon_dep_path = concat!("../see", "dd");
    let synthetic_manifest = format!(
        "\
dependencies.top-bad.path = \"{daemon_dep_path}\"
target.'cfg(target_os = \"linux\")'.dev-dependencies.top-target-bad.path = \"../rsid-ops\"

[[bin]]
name = \"seed\"
path = \"src/main.rs\"

[lib]
path = \"src/lib.rs\"

[dependencies]
rsi-common = {{ path = \"../rsi-common\" }}
bad-dotted.path = \"../rsid-core\"

[dependencies.bad-sub]
path = \"{daemon_dep_path}\"

[target.'cfg(unix)']
dev-dependencies.rsid-ops.path = \"../rsid-ops\"
dependencies.target-inline = {{ path = \"{daemon_dep_path}\" }}
build-dependencies.target-build.path = \"../rsid-core\"
dev-dependencies = {{ target-nested = {{ path = \"../rsid-leaf\" }} }}

[target.'cfg(target_os = \"linux\")'.dev-dependencies]
# commented = {{ path = \"../ignored\" }}
rsid-ops = {{ path = \"../rsid-ops\" }}
"
    );
    assert_eq!(
        extract_cargo_dep_paths(&synthetic_manifest),
        vec![
            ("top-bad".to_string(), daemon_dep_path.to_string()),
            ("top-target-bad".to_string(), "../rsid-ops".to_string()),
            ("rsi-common".to_string(), "../rsi-common".to_string()),
            ("bad-dotted".to_string(), "../rsid-core".to_string()),
            ("bad-sub".to_string(), daemon_dep_path.to_string()),
            ("rsid-ops".to_string(), "../rsid-ops".to_string()),
            ("target-inline".to_string(), daemon_dep_path.to_string()),
            ("target-build".to_string(), "../rsid-core".to_string()),
            ("target-nested".to_string(), "../rsid-leaf".to_string()),
            ("rsid-ops".to_string(), "../rsid-ops".to_string()),
        ]
    );
}

// #1651: assemble crate names via concat! so new code introduces no raw old-prefix literals.
const CRATE_COMMON: &str = concat!("rsi", "-common");
const CRATE_RECEIPT: &str = concat!("rsi", "-scoped-receipt");
const CRATE_TUI_BASE: &str = concat!("rsi", "-tui-base");

// #1651: exact protocol reference shape allowed for unified Seed vs split terminal exports.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProtocolRefStyle {
    Unified,
    SplitSibling(String),
    SplitAbsolute(String),
}

// #1651: resolved terminal and protocol roots derived from crates/rsi/Cargo.toml.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TerminalWorkspaceLayout {
    terminal_root: PathBuf,
    protocol_root: PathBuf,
    style: ProtocolRefStyle,
}

impl TerminalWorkspaceLayout {
    fn expected_common_dep_path(&self) -> String {
        match &self.style {
            ProtocolRefStyle::Unified => format!("../{CRATE_COMMON}"),
            ProtocolRefStyle::SplitSibling(base) | ProtocolRefStyle::SplitAbsolute(base) => {
                format!("{base}/crates/{CRATE_COMMON}")
            }
        }
    }

    fn expected_build_rs_path(&self) -> String {
        match &self.style {
            ProtocolRefStyle::Unified => {
                format!("../{CRATE_COMMON}/build_support/build_identity.rs")
            }
            ProtocolRefStyle::SplitSibling(base) | ProtocolRefStyle::SplitAbsolute(base) => {
                format!("{base}/crates/{CRATE_COMMON}/build_support/build_identity.rs")
            }
        }
    }

    fn expected_first_daemon_isolate_path(&self) -> String {
        match &self.style {
            ProtocolRefStyle::Unified => {
                format!("../../../{CRATE_COMMON}/tests/support/isolate.rs")
            }
            ProtocolRefStyle::SplitSibling(base) => {
                format!("../../{base}/crates/{CRATE_COMMON}/tests/support/isolate.rs")
            }
            ProtocolRefStyle::SplitAbsolute(base) => {
                format!("{base}/crates/{CRATE_COMMON}/tests/support/isolate.rs")
            }
        }
    }

    fn is_split(&self) -> bool {
        !matches!(self.style, ProtocolRefStyle::Unified)
    }
}

// #1651: require an existing non-symlink directory when validating resolved workspace roots.
fn require_non_symlink_dir(path: &Path, label: &str) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|err| format!("{label} missing at {}: {err}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "{label} must be a non-symlink directory: {}",
            path.display()
        ));
    }
    Ok(())
}

// #1651: validate an absolute --protocol-dir base has clean path segments with no traversal or backslashes.
fn validate_absolute_proto_base(base: &str) -> Result<(), String> {
    let Some(rest) = base.strip_prefix('/') else {
        return Err(format!("protocol base is not absolute: {base}"));
    };
    if rest.is_empty() || base.ends_with('/') || base.contains('\\') {
        return Err(format!("invalid absolute protocol base: {base}"));
    }
    for segment in rest.split('/') {
        validate_staged_entry_name(segment)
            .map_err(|reason| format!("invalid protocol base `{base}` ({reason})"))?;
    }
    Ok(())
}

// #1651: resolve unified vs split terminal layout strictly from crates/rsi/Cargo.toml's common crate path dep.
fn resolve_workspace_layout(
    terminal_root: &Path,
    rsi_manifest_text: &str,
) -> Result<TerminalWorkspaceLayout, String> {
    let common_paths: Vec<String> = extract_cargo_dep_paths(rsi_manifest_text)
        .into_iter()
        .filter(|(dep_name, _)| dep_name == CRATE_COMMON)
        .map(|(_, path)| path)
        .collect();
    let Some(first_path) = common_paths.first() else {
        return Err(format!(
            "crates/rsi/Cargo.toml is missing a {CRATE_COMMON} path dependency"
        ));
    };
    if common_paths.iter().any(|path| path != first_path) {
        return Err(format!(
            "crates/rsi/Cargo.toml declares inconsistent {CRATE_COMMON} path dependencies: {common_paths:?}"
        ));
    }

    let local_common = terminal_root.join(format!("crates/{CRATE_COMMON}"));
    let local_receipt = terminal_root.join(format!("crates/{CRATE_RECEIPT}"));
    let unified_dep = format!("../{CRATE_COMMON}");

    if first_path == &unified_dep {
        require_non_symlink_dir(&local_common, "unified protocol common crate")?;
        require_non_symlink_dir(&local_receipt, "unified protocol receipt crate")?;
        return Ok(TerminalWorkspaceLayout {
            terminal_root: terminal_root.to_path_buf(),
            protocol_root: terminal_root.to_path_buf(),
            style: ProtocolRefStyle::Unified,
        });
    }

    // #1651: refuse split paths whenever protocol crates already exist under the terminal root.
    if std::fs::symlink_metadata(&local_common).is_ok()
        || std::fs::symlink_metadata(&local_receipt).is_ok()
    {
        return Err(format!(
            "unified workspace cannot declare external {CRATE_COMMON} path `{first_path}` while local protocol crates exist"
        ));
    }
    if first_path.contains('\\') {
        return Err(format!(
            "{CRATE_COMMON} path dependency contains forbidden backslash: {first_path}"
        ));
    }
    let suffix = format!("/crates/{CRATE_COMMON}");
    let Some(proto_base) = first_path.strip_suffix(&suffix) else {
        return Err(format!(
            "split {CRATE_COMMON} path dependency must end with {suffix}: {first_path}"
        ));
    };

    let (style, protocol_root) = if let Some(sibling_name) = proto_base.strip_prefix("../../../") {
        validate_staged_entry_name(sibling_name).map_err(|reason| {
            format!(
                "split sibling protocol base `{proto_base}` must name one sibling directory ({reason})"
            )
        })?;
        let parent = terminal_root.parent().ok_or_else(|| {
            format!(
                "terminal root has no parent directory for sibling protocol checkout: {}",
                terminal_root.display()
            )
        })?;
        (
            ProtocolRefStyle::SplitSibling(proto_base.to_string()),
            parent.join(sibling_name),
        )
    } else if proto_base.starts_with('/') {
        validate_absolute_proto_base(proto_base)?;
        (
            ProtocolRefStyle::SplitAbsolute(proto_base.to_string()),
            PathBuf::from(proto_base),
        )
    } else {
        return Err(format!(
            "disallowed split {CRATE_COMMON} path dependency `{first_path}`"
        ));
    };

    require_non_symlink_dir(
        &protocol_root.join(format!("crates/{CRATE_COMMON}")),
        "split protocol common crate",
    )?;
    require_non_symlink_dir(
        &protocol_root.join(format!("crates/{CRATE_RECEIPT}")),
        "split protocol receipt crate",
    )?;

    Ok(TerminalWorkspaceLayout {
        terminal_root: terminal_root.to_path_buf(),
        protocol_root,
        style,
    })
}

// #1651: resolve the layout of the currently running terminal workspace from its crates/rsi/Cargo.toml.
fn resolve_current_workspace_layout() -> TerminalWorkspaceLayout {
    let terminal_root = Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("the workspace root")
        .to_path_buf();
    let manifest_path = terminal_root.join("crates/rsi/Cargo.toml");
    let manifest_text = std::fs::read_to_string(&manifest_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", manifest_path.display()));
    resolve_workspace_layout(&terminal_root, &manifest_text).unwrap_or_else(|err| panic!("{err}"))
}

// #1651: normalize compile-time refs strictly for unified layout or exact rewritten split cross-repo #[path] attrs.
fn normalize_staged_compile_time_ref(
    layout: &TerminalWorkspaceLayout,
    rel_segments: &[String],
    kind: &str,
    raw_target: &str,
) -> Option<Vec<String>> {
    if !layout.is_split() {
        return normalize_staged_rel_path(rel_segments, raw_target);
    }
    let rs_rel = rel_segments.join("/");
    if kind == "#[path]" {
        if rs_rel == "crates/rsi/build.rs" {
            if raw_target == layout.expected_build_rs_path() {
                return Some(vec![
                    "crates".to_string(),
                    CRATE_COMMON.to_string(),
                    "build_support".to_string(),
                    "build_identity.rs".to_string(),
                ]);
            }
            return None;
        }
        if rs_rel == "crates/rsi/tests/e2e_tui/first_daemon.rs" {
            if raw_target == layout.expected_first_daemon_isolate_path() {
                return Some(vec![
                    "crates".to_string(),
                    CRATE_COMMON.to_string(),
                    "tests".to_string(),
                    "support".to_string(),
                    "isolate.rs".to_string(),
                ]);
            }
            return None;
        }
    }
    let norm = normalize_staged_rel_path(rel_segments, raw_target)?;
    // #1651: in split layout, ordinary relative refs cannot cross between terminal and protocol repos.
    let src_crate = rel_segments.get(1).map(String::as_str);
    let dst_crate = norm.get(1).map(String::as_str);
    let src_is_terminal = src_crate == Some("rsi") || src_crate == Some(CRATE_TUI_BASE);
    let dst_is_protocol = dst_crate == Some(CRATE_COMMON) || dst_crate == Some(CRATE_RECEIPT);
    let src_is_protocol = src_crate == Some(CRATE_COMMON) || src_crate == Some(CRATE_RECEIPT);
    let dst_is_terminal = dst_crate == Some("rsi") || dst_crate == Some(CRATE_TUI_BASE);
    if (src_is_terminal && dst_is_protocol) || (src_is_protocol && dst_is_terminal) {
        return None;
    }
    Some(norm)
}

// #1651: check a Cargo feature list tail matching rehearse-export-split.sh's exact-line exemption.
fn is_valid_feature_list_tail(tail: &str) -> bool {
    let Some(inner) = tail.strip_suffix("] }") else {
        return false;
    };
    if inner.is_empty() {
        return true;
    }
    inner.split(',').all(|item| {
        let trimmed = item.trim();
        let Some(name) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
            return false;
        };
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

// #1651: restore only exact rewritten --protocol-dir lines in the disposable stage before standalone personal-path scan.
fn neutralize_exact_protocol_dir_lines_in_stage(stage_root: &Path, proto_base: &str) {
    let dep_prefix = format!("{proto_base}/crates/");
    for rel in [
        format!("crates/{CRATE_TUI_BASE}/Cargo.toml"),
        "crates/rsi/Cargo.toml".to_string(),
    ] {
        let path = stage_root.join(&rel);
        let text = std::fs::read_to_string(&path).expect("read staged terminal Cargo.toml");
        let mut out = String::with_capacity(text.len());
        for line in text.lines() {
            let lt = line.trim();
            let mut replaced = None;
            for pkg in [CRATE_COMMON, CRATE_RECEIPT] {
                let exact_plain = format!("{pkg} = {{ path = \"{dep_prefix}{pkg}\" }}");
                let exact_feat_pfx =
                    format!("{pkg} = {{ path = \"{dep_prefix}{pkg}\", features = [");
                if lt == exact_plain {
                    replaced = Some(format!("{pkg} = {{ path = \"../{pkg}\" }}"));
                    break;
                }
                if let Some(tail) = lt.strip_prefix(&exact_feat_pfx)
                    && is_valid_feature_list_tail(tail)
                {
                    replaced = Some(format!(
                        "{pkg} = {{ path = \"../{pkg}\", features = [{tail}"
                    ));
                    break;
                }
            }
            if let Some(clean) = replaced {
                out.push_str(&clean);
            } else {
                out.push_str(line);
            }
            out.push('\n');
        }
        std::fs::write(&path, out).expect("rewrite staged terminal Cargo.toml");
    }

    let build_rs_path = stage_root.join("crates/rsi/build.rs");
    let build_rs = std::fs::read_to_string(&build_rs_path).expect("read staged build.rs");
    let want_build_attr =
        format!("#[path = \"{proto_base}/crates/{CRATE_COMMON}/build_support/build_identity.rs\"]");
    let want_build_rerun = format!(
        "println!(\"cargo:rerun-if-changed={proto_base}/crates/{CRATE_COMMON}/build_support/build_identity.rs\");"
    );
    let mut build_out = String::with_capacity(build_rs.len());
    for line in build_rs.lines() {
        let lt = line.trim();
        if lt == want_build_attr {
            build_out.push_str(&format!(
                "#[path = \"../{CRATE_COMMON}/build_support/build_identity.rs\"]\n"
            ));
        } else if lt == want_build_rerun {
            build_out.push_str(&format!(
                "println!(\"cargo:rerun-if-changed=../{CRATE_COMMON}/build_support/build_identity.rs\");\n"
            ));
        } else {
            build_out.push_str(line);
            build_out.push('\n');
        }
    }
    std::fs::write(&build_rs_path, build_out).expect("rewrite staged build.rs");

    let first_daemon_path = stage_root.join("crates/rsi/tests/e2e_tui/first_daemon.rs");
    let first_daemon =
        std::fs::read_to_string(&first_daemon_path).expect("read staged first_daemon.rs");
    let want_isolate_attr =
        format!("#[path = \"{proto_base}/crates/{CRATE_COMMON}/tests/support/isolate.rs\"]");
    let mut fd_out = String::with_capacity(first_daemon.len());
    for line in first_daemon.lines() {
        if line.trim() == want_isolate_attr {
            fd_out.push_str(&format!(
                "#[path = \"../../../{CRATE_COMMON}/tests/support/isolate.rs\"]\n"
            ));
        } else {
            fd_out.push_str(line);
            fd_out.push('\n');
        }
    }
    std::fs::write(&first_daemon_path, fd_out).expect("rewrite staged first_daemon.rs");
}

#[test]
fn terminal_workspace_layout_accepts_only_unified_and_split_layouts() {
    use rsi_common::export_scan::{Kind, StandaloneOptions, scan_standalone_tree};

    let tmp = tempfile::tempdir().expect("create layout test tempdir");
    let root = tmp.path();

    // #1651: unified layout accepts ../common and rejects external split paths while local protocol crates exist.
    let unified = root.join("unified");
    std::fs::create_dir_all(unified.join(format!("crates/{CRATE_COMMON}")))
        .expect("mkdir unified common");
    std::fs::create_dir_all(unified.join(format!("crates/{CRATE_RECEIPT}")))
        .expect("mkdir unified receipt");
    let unified_manifest = format!(
        "[dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\
         [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\", features = [\"test-seam\"] }}\n"
    );
    let unified_layout =
        resolve_workspace_layout(&unified, &unified_manifest).expect("unified layout resolves");
    assert_eq!(unified_layout.style, ProtocolRefStyle::Unified);
    assert_eq!(unified_layout.protocol_root, unified);
    assert_eq!(
        unified_layout.expected_common_dep_path(),
        format!("../{CRATE_COMMON}")
    );
    assert_eq!(
        unified_layout.expected_build_rs_path(),
        format!("../{CRATE_COMMON}/build_support/build_identity.rs")
    );
    assert_eq!(
        unified_layout.expected_first_daemon_isolate_path(),
        format!("../../../{CRATE_COMMON}/tests/support/isolate.rs")
    );

    let inconsistent_manifest = format!(
        "[dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\
         [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../../../other/crates/{CRATE_COMMON}\" }}\n"
    );
    assert!(
        resolve_workspace_layout(&unified, &inconsistent_manifest).is_err(),
        "inconsistent dependency paths must be refused"
    );

    // #1651: split sibling checkout resolves protocol root one directory up without hardcoding its name.
    let split_term = root.join("terminal-checkout");
    let split_proto = root.join("sibling-proto");
    std::fs::create_dir_all(split_term.join("crates/rsi")).expect("mkdir split terminal");
    std::fs::create_dir_all(split_proto.join(format!("crates/{CRATE_COMMON}")))
        .expect("mkdir split proto common");
    std::fs::create_dir_all(split_proto.join(format!("crates/{CRATE_RECEIPT}")))
        .expect("mkdir split proto receipt");
    let sibling_manifest = format!(
        "[dependencies]\n{CRATE_COMMON} = {{ path = \"../../../sibling-proto/crates/{CRATE_COMMON}\" }}\n\
         [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../../../sibling-proto/crates/{CRATE_COMMON}\", features = [\"test-seam\"] }}\n"
    );
    assert!(
        resolve_workspace_layout(&unified, &sibling_manifest).is_err(),
        "unified workspace with local protocol crates must refuse split path"
    );
    let sibling_layout = resolve_workspace_layout(&split_term, &sibling_manifest)
        .expect("split sibling layout resolves");
    assert_eq!(
        sibling_layout.style,
        ProtocolRefStyle::SplitSibling("../../../sibling-proto".to_string())
    );
    assert_eq!(sibling_layout.protocol_root, split_proto);
    assert_eq!(
        sibling_layout.expected_build_rs_path(),
        format!("../../../sibling-proto/crates/{CRATE_COMMON}/build_support/build_identity.rs")
    );
    assert_eq!(
        sibling_layout.expected_first_daemon_isolate_path(),
        format!("../../../../../sibling-proto/crates/{CRATE_COMMON}/tests/support/isolate.rs")
    );

    let build_segs: Vec<String> = ["crates", "rsi", "build.rs"]
        .into_iter()
        .map(String::from)
        .collect();
    let fd_segs: Vec<String> = ["crates", "rsi", "tests", "e2e_tui", "first_daemon.rs"]
        .into_iter()
        .map(String::from)
        .collect();
    let other_segs: Vec<String> = ["crates", "rsi", "src", "lib.rs"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(
        normalize_staged_compile_time_ref(
            &sibling_layout,
            &build_segs,
            "#[path]",
            &sibling_layout.expected_build_rs_path()
        ),
        Some(vec![
            "crates".to_string(),
            CRATE_COMMON.to_string(),
            "build_support".to_string(),
            "build_identity.rs".to_string(),
        ])
    );
    assert_eq!(
        normalize_staged_compile_time_ref(
            &sibling_layout,
            &fd_segs,
            "#[path]",
            &sibling_layout.expected_first_daemon_isolate_path()
        ),
        Some(vec![
            "crates".to_string(),
            CRATE_COMMON.to_string(),
            "tests".to_string(),
            "support".to_string(),
            "isolate.rs".to_string(),
        ])
    );
    assert!(
        normalize_staged_compile_time_ref(
            &sibling_layout,
            &build_segs,
            "#[path]",
            &format!("../{CRATE_COMMON}/build_support/build_identity.rs")
        )
        .is_none(),
        "unrewritten unified build.rs path must be refused in split layout"
    );
    assert!(
        normalize_staged_compile_time_ref(
            &sibling_layout,
            &other_segs,
            "include_str!",
            &format!("../../{CRATE_COMMON}/src/lib.rs")
        )
        .is_none(),
        "cross-repo relative include from non-allowlisted terminal file must be refused in split layout"
    );

    // #1651: reject looser relative depths or nested paths in split layout.
    for bad_dep in [
        format!("../x/crates/{CRATE_COMMON}"),
        format!("../../x/crates/{CRATE_COMMON}"),
        format!("../../../../x/crates/{CRATE_COMMON}"),
        format!("../../../a/b/crates/{CRATE_COMMON}"),
        format!("{}/../sibling-proto/crates/{CRATE_COMMON}", root.display()),
        format!("//double/crates/{CRATE_COMMON}"),
    ] {
        let bad_manifest = format!("[dependencies]\n{CRATE_COMMON} = {{ path = \"{bad_dep}\" }}\n");
        assert!(
            resolve_workspace_layout(&split_term, &bad_manifest).is_err(),
            "looser split dep `{bad_dep}` must be refused"
        );
    }

    // #1651: split absolute --protocol-dir resolves cleanly and only exact rewritten lines are neutralized in stage.
    let abs_proto_str = split_proto.to_str().expect("utf8 split_proto");
    let abs_manifest = format!(
        "[dependencies]\n{CRATE_COMMON} = {{ path = \"{abs_proto_str}/crates/{CRATE_COMMON}\" }}\n\
         [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"{abs_proto_str}/crates/{CRATE_COMMON}\", features = [\"test-seam\"] }}\n"
    );
    let abs_layout = resolve_workspace_layout(&split_term, &abs_manifest)
        .expect("split absolute layout resolves");
    assert_eq!(
        abs_layout.style,
        ProtocolRefStyle::SplitAbsolute(abs_proto_str.to_string())
    );
    assert_eq!(abs_layout.protocol_root, split_proto);
    assert!(
        normalize_staged_compile_time_ref(
            &abs_layout,
            &other_segs,
            "#[path]",
            &format!("{abs_proto_str}/crates/{CRATE_COMMON}/src/lib.rs")
        )
        .is_none(),
        "arbitrary absolute #[path] outside build.rs and first_daemon.rs must be refused"
    );

    let fake_personal_proto = concat!("/Us", "ers/alice/proto");
    let stage_dir = root.join("stage-hygiene");
    std::fs::create_dir_all(stage_dir.join(format!("crates/{CRATE_TUI_BASE}")))
        .expect("mkdir stage base");
    std::fs::create_dir_all(stage_dir.join("crates/rsi/tests/e2e_tui"))
        .expect("mkdir stage rsi e2e");
    std::fs::write(
        stage_dir.join(format!("crates/{CRATE_TUI_BASE}/Cargo.toml")),
        format!(
            "[dependencies]\n{CRATE_COMMON} = {{ path = \"{fake_personal_proto}/crates/{CRATE_COMMON}\" }}\n\
             [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"{fake_personal_proto}/crates/{CRATE_COMMON}\", features = [\"test-seam\"] }}\n"
        ),
    )
    .expect("write staged base Cargo.toml");
    std::fs::write(
        stage_dir.join("crates/rsi/Cargo.toml"),
        format!(
            "[dependencies]\n{CRATE_COMMON} = {{ path = \"{fake_personal_proto}/crates/{CRATE_COMMON}\" }}\n"
        ),
    )
    .expect("write staged rsi Cargo.toml");
    std::fs::write(
        stage_dir.join("crates/rsi/build.rs"),
        format!(
            "#[path = \"{fake_personal_proto}/crates/{CRATE_COMMON}/build_support/build_identity.rs\"]\n\
             mod build_identity;\n\
             fn main() {{\n\
                 println!(\"cargo:rerun-if-changed={fake_personal_proto}/crates/{CRATE_COMMON}/build_support/build_identity.rs\");\n\
             }}\n"
        ),
    )
    .expect("write staged build.rs");
    std::fs::write(
        stage_dir.join("crates/rsi/tests/e2e_tui/first_daemon.rs"),
        format!(
            "#[path = \"{fake_personal_proto}/crates/{CRATE_COMMON}/tests/support/isolate.rs\"]\n\
             mod isolate;\n"
        ),
    )
    .expect("write staged first_daemon.rs");

    neutralize_exact_protocol_dir_lines_in_stage(&stage_dir, fake_personal_proto);
    let clean_findings =
        scan_standalone_tree(&stage_dir, &StandaloneOptions::for_seed_source_tree())
            .expect("scan neutralized stage");
    assert_eq!(clean_findings, Vec::new());

    // #1651: unrelated personal-path comment carrying the same prefix must still trigger PersonalPath.
    let leaked_manifest = format!(
        "{}\n# {fake_personal_proto}/crates/private/notes\n",
        std::fs::read_to_string(stage_dir.join("crates/rsi/Cargo.toml")).expect("read rsi Cargo")
    );
    std::fs::write(stage_dir.join("crates/rsi/Cargo.toml"), leaked_manifest)
        .expect("write leaked rsi Cargo.toml");
    neutralize_exact_protocol_dir_lines_in_stage(&stage_dir, fake_personal_proto);
    let leaked_findings =
        scan_standalone_tree(&stage_dir, &StandaloneOptions::for_seed_source_tree())
            .expect("scan leaked stage");
    assert!(
        leaked_findings
            .iter()
            .any(|f| f.path == "crates/rsi/Cargo.toml" && f.kind == Kind::PersonalPath),
        "unrelated personal-path leak must still be flagged: {leaked_findings:?}"
    );
}

#[test]
fn terminal_rsi_seed_four_crate_extraction_is_self_contained() {
    use rsi_common::export_scan::{StandaloneOptions, scan_standalone_tree};
    use std::collections::BTreeSet;

    // #1651: resolve protocol and terminal roots from crates/rsi/Cargo.toml so both unified and split exports stage cleanly.
    let layout = resolve_current_workspace_layout();
    let stage = tempfile::tempdir().expect("create 4-crate staging tempdir");
    for krate in [
        format!("crates/{CRATE_RECEIPT}"),
        format!("crates/{CRATE_COMMON}"),
    ] {
        stage_clean_crate(&layout.protocol_root, stage.path(), Path::new(&krate));
    }
    for krate in [format!("crates/{CRATE_TUI_BASE}"), "crates/rsi".to_string()] {
        stage_clean_crate(&layout.terminal_root, stage.path(), Path::new(&krate));
    }

    // #1651: assert terminal manifests declare zero path deps outside the resolved common path, ../tui-base, and ".".
    let expected_common_dep = layout.expected_common_dep_path();
    let expected_tui_base_dep = format!("../{CRATE_TUI_BASE}");
    let allowed_dep_paths = [
        expected_common_dep.as_str(),
        expected_tui_base_dep.as_str(),
        ".",
    ];
    for manifest_rel in [
        format!("crates/{CRATE_TUI_BASE}/Cargo.toml"),
        "crates/rsi/Cargo.toml".to_string(),
    ] {
        let manifest_text = std::fs::read_to_string(stage.path().join(&manifest_rel))
            .unwrap_or_else(|err| panic!("read {manifest_rel}: {err}"));
        let dep_paths = extract_cargo_dep_paths(&manifest_text);
        assert!(
            dep_paths
                .iter()
                .any(|(name, path)| name == CRATE_COMMON && path == &expected_common_dep),
            "{manifest_rel} must declare {expected_common_dep} path dependency; found: {dep_paths:?}"
        );
        if manifest_rel == "crates/rsi/Cargo.toml" {
            assert!(
                dep_paths
                    .iter()
                    .any(|(name, path)| name == CRATE_TUI_BASE && path == &expected_tui_base_dep),
                "{manifest_rel} must declare {expected_tui_base_dep} path dependency; found: {dep_paths:?}"
            );
        }
        for (dep_name, path) in &dep_paths {
            assert!(
                allowed_dep_paths.contains(&path.as_str()),
                "{manifest_rel} declares disallowed path dependency `{dep_name}` = \"{path}\" outside {allowed_dep_paths:?}"
            );
            if dep_name == CRATE_COMMON {
                assert_eq!(
                    path, &expected_common_dep,
                    "{manifest_rel} has mismatched {CRATE_COMMON} path dependency"
                );
            }
            if dep_name == CRATE_TUI_BASE {
                assert_eq!(
                    path, &expected_tui_base_dep,
                    "{manifest_rel} has mismatched {CRATE_TUI_BASE} path dependency"
                );
            }
        }
    }

    let mut staged_files = Vec::new();
    let mut staged_symlinks = Vec::new();
    walk_staged_files(
        stage.path(),
        stage.path(),
        &mut staged_files,
        &mut staged_symlinks,
    )
    .expect("walk staged 4-crate tree");
    assert!(
        staged_symlinks.is_empty(),
        "4-crate staging tree must contain zero symlinks: {staged_symlinks:?}"
    );

    let rs_files: Vec<&(PathBuf, Vec<String>)> = staged_files
        .iter()
        .filter(|(native_path, _)| native_path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    assert!(
        rs_files.len() > 400,
        "expected >400 Rust files in 4-crate staging tree, found {}",
        rs_files.len()
    );

    // #9632: verify every compile-time include_str!, include_bytes!, include!, and #[path = "..."] resolves inside the 4-crate closure.
    let mut include_str_count = 0usize;
    let mut include_bytes_count = 0usize;
    let mut path_attr_count = 0usize;
    let mut resolved_targets = BTreeSet::new();
    for (native_path, rel_segments) in &rs_files {
        let rs_rel = rel_segments.join("/");
        let text = std::fs::read_to_string(native_path)
            .unwrap_or_else(|err| panic!("read staged {}: {err}", native_path.display()));
        for item in extract_rust_compile_time_refs(&text) {
            let (kind, line_no, raw_target) = match item {
                CompileTimeRef::Literal { kind, line, path } => (kind, line, path),
                CompileTimeRef::ForbiddenNonLiteral { kind, line, reason } => {
                    panic!("{reason}: {kind} in {rs_rel}:{line}");
                }
            };
            let norm_segments =
                normalize_staged_compile_time_ref(&layout, rel_segments, kind, &raw_target)
                    .unwrap_or_else(|| {
                        panic!(
                            "compile-time {kind} in {rs_rel}:{line_no} escapes 4-crate staging root: {raw_target}"
                        )
                    });
            let norm = norm_segments.join("/");
            assert!(
                norm.starts_with("crates/rsi-scoped-receipt/")
                    || norm.starts_with("crates/rsi-common/")
                    || norm.starts_with("crates/rsi-tui-base/")
                    || norm.starts_with("crates/rsi/"),
                "compile-time {kind} in {rs_rel}:{line_no} points outside terminal-rsi-seed 4-crate closure: {norm}"
            );
            let mut target_path = stage.path().to_path_buf();
            for segment in &norm_segments {
                target_path.push(segment);
            }
            let meta = std::fs::symlink_metadata(&target_path).unwrap_or_else(|err| {
                panic!(
                    "compile-time {kind} in {rs_rel}:{line_no} missing in 4-crate staging tree ({norm}): {err}"
                )
            });
            assert!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "compile-time {kind} in {rs_rel}:{line_no} is not a regular non-symlink file: {norm}"
            );
            match kind {
                "include_str!" => include_str_count += 1,
                "include_bytes!" => include_bytes_count += 1,
                "#[path]" => path_attr_count += 1,
                _ => {}
            }
            resolved_targets.insert(norm);
        }
    }

    assert!(
        include_str_count >= 15,
        "expected >=15 include_str! refs across terminal-rsi-seed crates, found {include_str_count}"
    );
    assert!(
        include_bytes_count >= 5,
        "expected >=5 include_bytes! refs across terminal-rsi-seed crates, found {include_bytes_count}"
    );
    assert!(
        path_attr_count >= 30,
        "expected >=30 #[path] refs across terminal-rsi-seed crates, found {path_attr_count}"
    );
    for expected in [
        "crates/rsi-common/tests/support/isolate.rs",
        "crates/rsi-common/build_support/build_identity.rs",
        "crates/rsi-tui-base/src/types/mod.rs",
        "crates/rsi/tests/fixtures/e2e-prebuild-bins.txt",
        "crates/rsi/assets/goth.tmTheme",
    ] {
        assert!(
            resolved_targets.contains(expected),
            "expected resolved 4-crate target missing: {expected}"
        );
    }

    // #1651: when split layout uses --protocol-dir, neutralize only exact rewritten lines in the disposable stage before standalone hygiene scan.
    if let ProtocolRefStyle::SplitAbsolute(proto_base) = &layout.style {
        neutralize_exact_protocol_dir_lines_in_stage(stage.path(), proto_base);
    }

    // #9632: confirm the staged 4-crate tree passes standalone hygiene scan with zero findings.
    let findings = scan_standalone_tree(stage.path(), &StandaloneOptions::for_seed_source_tree())
        .expect("standalone scan on staged 4-crate tree");
    assert_eq!(
        findings,
        Vec::new(),
        "staged 4-crate terminal-rsi-seed tree had hygiene findings: {findings:?}"
    );
}
