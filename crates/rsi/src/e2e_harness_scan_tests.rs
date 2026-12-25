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
    let profile =
        std::fs::read_to_string(root.join(".rsi/project.toml")).expect(".rsi/project.toml");
    assert!(
        !profile.contains("e2e_tui"),
        "the recipe must not run the e2e_tui target"
    );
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
    assert!(
        code(&text).contains("#[path = \"../../../seedd/tests/support/isolate.rs\"]\nmod isolate;")
    );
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
    let ours = fake_claude(&first_daemon_text());
    let root = Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("the workspace root")
        .to_path_buf();
    let theirs = std::fs::read_to_string(root.join("crates/seedd/tests/support/mod.rs"))
        .expect("the daemon's test support file");
    // Their constant is `pub const`; the text between the quotes is the same.
    let opening = "const FAKE_CLAUDE: &str = r#\"";
    let start = theirs.find(opening).expect("their constant") + opening.len();
    let length = theirs[start..].find("\"#;").expect("their closing");
    assert_eq!(ours, theirs[start..start + length]);
    // The source commit and file are named beside the copy.
    let text = first_daemon_text();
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
