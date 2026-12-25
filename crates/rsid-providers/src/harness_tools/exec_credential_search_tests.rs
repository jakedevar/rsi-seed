//! #7428, #7585: a recursive search over a tree that holds `.netrc`,
//! `.pypirc`, `.git-credentials` and docker `config.json` returns no value to
//! the model through the Harness `shell` and `exec_command` tools, plain,
//! coloured and on a terminal; the searches that drop the file path are
//! refused. Real `grep`, `git grep --no-index` and (when installed) `rg` run
//! over fixture trees in fresh temporary directories; every value is a fixture.

use super::*;
use rsi_common::credential_file_guard::REGISTRY_CREDENTIAL_MARKER;
use rsi_common::credential_file_lines::CREDENTIAL_FILE_LINE_MARKER;
use rsi_common::credential_search_guard::RECURSIVE_SEARCH_REFUSAL;

/// A fixture value, assembled from parts; never a real token.
fn fixture_value() -> String {
    ["fx7428", "Hn5t", "Zr2q"].concat()
}

/// No 8-byte window of `value` survives in `rendered`.
fn assert_no_fragment(rendered: &str, value: &str, case: &str) {
    let leaked = value
        .as_bytes()
        .windows(8)
        .any(|window| rendered.as_bytes().windows(8).any(|seen| seen == window));
    assert!(
        !leaked,
        "{case}: output kept a fragment of the value: {rendered:?}"
    );
}

/// The tree: generic-key credential files at the root and in a package, an npm
/// file, and an ordinary file whose line must stay visible.
fn fixture_tree(value: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("fixture dir");
    let path = root.path();
    std::fs::create_dir_all(path.join("pkg/.docker")).unwrap();
    for (file, text) in [
        (
            ".netrc",
            format!("machine h.invalid login u password {value}\n"),
        ),
        (
            "pkg/.pypirc",
            format!("[pypi]\nusername = __token__\npassword = {value}\n"),
        ),
        (".git-credentials", format!("https://u:{value}@h.invalid\n")),
        (
            "pkg/.docker/config.json",
            format!(
                "{{\n  \"auths\": {{\n    \"h.invalid\": {{\n      \"auth\": \"{value}\"\n    }}\n  }}\n}}\n"
            ),
        ),
        (".npmrc", format!("//h.invalid/:_authToken={value}\n")),
        ("notes.txt", "fx7428 notes stay visible\n".to_string()),
    ] {
        std::fs::write(path.join(file), text).unwrap();
    }
    root
}

fn context_in(working_dir: &Path) -> ToolContext {
    ToolContext {
        session_id: None,
        working_dir: working_dir.to_path_buf(),
        cancel: CancellationToken::new(),
        event_sink: None,
        policy: rsid_harness::tools::ToolPolicy {
            max_output_bytes: 64 * 1024,
            ..rsid_harness::tools::ToolPolicy::default()
        },
    }
}

fn has_rg() -> bool {
    std::process::Command::new("rg")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn grep_has_initial_tab() -> bool {
    std::process::Command::new("grep")
        .args(["-T", "-e", "x", "/dev/null"])
        .output()
        .is_ok_and(|output| output.status.code() != Some(2))
}

/// The searches every form of which is run; the `rg` ones only where it is
/// installed.
fn search_commands() -> Vec<&'static str> {
    let mut commands = vec![
        "grep -r fx7428 .",
        "grep -R -n fx7428 .",
        "grep -rn -C1 fx7428 .",
        "grep -r --color=always fx7428 .",
        "git grep --no-index -n fx7428",
        "git grep --no-index -n --color=always fx7428",
        "grep -r fx7428 pkg/",
    ];
    if has_rg() {
        commands.extend([
            "rg --hidden fx7428 .",
            "rg -uu -n fx7428 .",
            "rg --hidden --color=always fx7428 .",
            "rg -uu --heading -n fx7428 .",
            "rg -uu --color=always -i AUTH .",
        ]);
    }
    commands
}

/// What a search output must show: a marker for the credential lines and the
/// ordinary line in full, unless the search was scoped away from it.
fn assert_search_output(command: &str, output: &str, value: &str) {
    assert_no_fragment(output, value, command);
    assert!(
        output.contains(CREDENTIAL_FILE_LINE_MARKER) || output.contains(REGISTRY_CREDENTIAL_MARKER),
        "{command}: {output:?}"
    );
    if !command.contains("pkg/") && !command.contains("AUTH") {
        assert!(
            output.contains("notes stay visible"),
            "{command}: {output:?}"
        );
    }
}

const REFUSED: [&str; 6] = [
    "grep -rh fx7428 .",
    "grep -rz fx7428 .",
    "rg --hidden --null-data fx7428",
    "find . -type f -exec cat {} +",
    "rg -I --hidden fx7428",
    "git grep --no-index -h fx7428",
];

#[tokio::test]
async fn shell_recursive_searches_reaching_credential_files_return_no_value() {
    let value = fixture_value();
    let tree = fixture_tree(&value);
    for command in search_commands() {
        let result = super::super::shell::ShellTool::default()
            .execute_with_context(json!({"command": command}), &context_in(tree.path()))
            .await;
        assert!(result.success, "{command}: {:?}", result.error_msg);
        assert_search_output(command, &result.output, &value);
    }
    for command in REFUSED {
        let result = super::super::shell::ShellTool::default()
            .execute_with_context(json!({"command": command}), &context_in(tree.path()))
            .await;
        assert!(!result.success, "{command}");
        assert_eq!(
            result.error_msg.as_deref(),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
        assert_eq!(result.output, "", "{command}");
    }
}

#[tokio::test]
async fn exec_recursive_searches_reaching_credential_files_return_no_value() {
    let value = fixture_value();
    let tree = fixture_tree(&value);
    let registry = default_process_registry();
    for command in search_commands() {
        let result = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .execute_with_context(
                json!({"cmd": command, "yield_time_ms": 10000}),
                &context_in(tree.path()),
            )
            .await;
        let text = result_text(&result);
        let typed: Value = serde_json::from_str(&text).expect("typed JSON result");
        assert_eq!(typed["exit_code"], 0, "{command}: {typed}");
        assert_no_fragment(&text, &value, command);
        assert_search_output(
            command,
            typed["output"].as_str().unwrap_or_default(),
            &value,
        );
    }
    for command in REFUSED {
        let result = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .execute_with_context(json!({"cmd": command}), &context_in(tree.path()))
            .await;
        let text = result_text(&result);
        assert!(text.contains(RECURSIVE_SEARCH_REFUSAL), "{command}: {text}");
        assert_no_fragment(&text, &value, command);
    }
    registry.shutdown_processes().await;
}

/// #7585 on the terminal path: `rg` colours and groups by heading on a tty by
/// default, `grep --color=auto` and `git grep --color=auto` colour, and `rg -i
/// AUTH` puts the highlight inside the npm key.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn exec_tty_recursive_searches_reaching_credential_files_return_no_value() {
    let value = fixture_value();
    let tree = fixture_tree(&value);
    let registry = default_process_registry();
    let mut commands = vec![
        "grep -r --color=auto fx7428 .",
        "git grep --no-index -n --color=auto fx7428",
    ];
    if has_rg() {
        commands.extend(["rg --hidden fx7428 .", "rg -uu -i AUTH ."]);
    }
    for command in commands {
        let result = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .execute_with_context(
                json!({"cmd": command, "tty": true, "yield_time_ms": 10000}),
                &context_in(tree.path()),
            )
            .await;
        let text = result_text(&result);
        let typed: Value = serde_json::from_str(&text).expect("typed JSON result");
        if typed["error_code"] == "tty_unavailable" {
            registry.shutdown_processes().await;
            return;
        }
        assert_no_fragment(&text, &value, command);
        assert_search_output(
            command,
            typed["output"].as_str().unwrap_or_default(),
            &value,
        );
    }
    registry.shutdown_processes().await;
}

/// A fixture value for the #7611 forms, assembled from parts.
fn context_value() -> String {
    ["fx7611", "Kd3w", "Pm8v"].concat()
}

/// #7611: a `.netrc` in the documented multi-line layout (the password is a
/// context line of its own), one in the one-line layout (the line before a
/// match is `git grep -p`'s function line), an ordinary file every pattern
/// matches, and two ordinary files whose difference is a bare registry key.
fn context_tree(value: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("fixture dir");
    let path = root.path();
    let multi_line: String = [("a", "u"), ("b", "w"), ("c", "z")]
        .iter()
        .map(|(host, login)| {
            format!("machine {host}.invalid\n  login {login}\n  password {value}\n")
        })
        .collect();
    for (file, text) in [
        ("_netrc", multi_line),
        (
            ".netrc",
            format!(
                "machine a.invalid login u password {value}\n\
                 machine b.invalid login w password {value}\n"
            ),
        ),
        (
            "notes.txt",
            "machine b.invalid, machine c.invalid, login w: notes stay visible\n".to_string(),
        ),
        ("old.txt", format!("registry=x\n_password={value}\n")),
        ("new.txt", format!("registry=x\n_authToken={value}\n")),
    ] {
        std::fs::write(path.join(file), text).unwrap();
    }
    root
}

/// The #7611 search forms: context lines without `-n`, `grep -T`, `git grep
/// -p`/`-W`, and `find -exec grep -H`, which names the file on every line.
fn context_commands() -> Vec<&'static str> {
    let mut commands = vec![
        "grep -r -A2 'machine c' .",
        "grep -r -B2 'machine c' .",
        "git grep --no-index -p 'machine b'",
        "git grep --no-index -n -p 'machine b'",
        "git grep --no-index -W 'login w'",
        "git grep --no-index --heading -n -W 'login w'",
        "find . -type f -exec grep -H -A2 'machine c' {} +",
    ];
    if grep_has_initial_tab() {
        commands.extend([
            "grep -rn -T -A2 'machine b' .",
            "grep -rT -A2 'machine b' .",
        ]);
    }
    if has_rg() {
        commands.extend(["rg -uu -C1 'login w' .", "rg -uu -n -C2 'machine b' ."]);
    }
    commands
}

/// Diffs of a bare registry key behind markers, a prefix, an indicator,
/// word-diff brackets and colour (#7596, #7598). `git diff --no-index` exits
/// 1 when the files differ.
const DIFF_COMMANDS: [&str; 6] = [
    "git diff --no-index old.txt new.txt",
    "git diff --no-index --color=always old.txt new.txt",
    "git diff --no-index --line-prefix=': ' old.txt new.txt",
    "git diff --no-index '--output-indicator-new=>' '--output-indicator-old=<' old.txt new.txt",
    "git diff --no-index --word-diff -- old.txt new.txt",
    "git diff --no-index --word-diff=color -- old.txt new.txt",
];

const CONTEXT_REFUSED: [(&str, &str); 7] = [
    ("grep -rz 'machine c' .", RECURSIVE_SEARCH_REFUSAL),
    (
        "find . -type f -exec grep -H -z 'machine c' {} +",
        RECURSIVE_SEARCH_REFUSAL,
    ),
    (
        "find . -type f -exec grep -H machine + -h {} +",
        RECURSIVE_SEARCH_REFUSAL,
    ),
    (
        "find . -name .git -prune -o -type f -exec cat {} +",
        RECURSIVE_SEARCH_REFUSAL,
    ),
    (
        "rg --hidden --path-separator X fx7611 .",
        RECURSIVE_SEARCH_REFUSAL,
    ),
    (
        "git diff --no-index --line-prefix=x old.txt new.txt",
        rsi_common::credential_search_guard::DIFF_PREFIX_REFUSAL,
    ),
    (
        "git diff --no-index --output-indicator-new=a old.txt new.txt",
        rsi_common::credential_search_guard::DIFF_PREFIX_REFUSAL,
    ),
];

fn assert_context_output(command: &str, output: &str, value: &str) {
    assert_no_fragment(output, value, command);
    assert!(
        output.contains(CREDENTIAL_FILE_LINE_MARKER),
        "{command}: {output:?}"
    );
    assert!(
        output.contains("notes stay visible"),
        "{command}: {output:?}"
    );
}

#[tokio::test]
async fn shell_context_and_diff_lines_of_credential_files_return_no_value() {
    let value = context_value();
    let tree = context_tree(&value);
    let run = |command: &'static str| {
        let context = context_in(tree.path());
        async move {
            super::super::shell::ShellTool::default()
                .execute_with_context(json!({"command": command}), &context)
                .await
        }
    };
    for command in context_commands() {
        let result = run(command).await;
        assert!(result.success, "{command}: {:?}", result.error_msg);
        assert_context_output(command, &result.output, &value);
    }
    for command in DIFF_COMMANDS {
        let result = run(command).await;
        let shown = format!("{}{}", result.output, result.error_msg.unwrap_or_default());
        assert_no_fragment(&shown, &value, command);
        assert!(
            shown.contains(REGISTRY_CREDENTIAL_MARKER),
            "{command}: {shown:?}"
        );
    }
    for (command, refusal) in CONTEXT_REFUSED {
        let result = run(command).await;
        assert!(!result.success, "{command}");
        assert_eq!(result.error_msg.as_deref(), Some(refusal), "{command}");
        assert_eq!(result.output, "", "{command}");
    }
}

#[tokio::test]
async fn exec_context_and_diff_lines_of_credential_files_return_no_value() {
    let value = context_value();
    let tree = context_tree(&value);
    let registry = default_process_registry();
    for command in context_commands() {
        let result = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .execute_with_context(
                json!({"cmd": command, "yield_time_ms": 10000}),
                &context_in(tree.path()),
            )
            .await;
        let text = result_text(&result);
        let typed: Value = serde_json::from_str(&text).expect("typed JSON result");
        assert_eq!(typed["exit_code"], 0, "{command}: {typed}");
        assert_no_fragment(&text, &value, command);
        assert_context_output(
            command,
            typed["output"].as_str().unwrap_or_default(),
            &value,
        );
    }
    for command in DIFF_COMMANDS {
        let result = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .execute_with_context(
                json!({"cmd": command, "yield_time_ms": 10000}),
                &context_in(tree.path()),
            )
            .await;
        let text = result_text(&result);
        let typed: Value = serde_json::from_str(&text).expect("typed JSON result");
        assert_eq!(typed["exit_code"], 1, "{command}: {typed}");
        assert_no_fragment(&text, &value, command);
        assert!(
            text.contains(REGISTRY_CREDENTIAL_MARKER),
            "{command}: {text}"
        );
    }
    for (command, refusal) in CONTEXT_REFUSED {
        let result = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .execute_with_context(json!({"cmd": command}), &context_in(tree.path()))
            .await;
        let text = result_text(&result);
        assert!(text.contains(refusal), "{command}: {text}");
        assert_no_fragment(&text, &value, command);
    }
    registry.shutdown_processes().await;
}

/// #7626 B1: stores that name their directory, under plain relative roots. A
/// GNU stow tree keeps the real `gh` store at `dotfiles/gh/.config/gh/`, and
/// a project may commit a docker config under `src/`.
fn store_tree(value: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("fixture dir");
    let path = root.path();
    for (file, text) in [
        (
            "dotfiles/gh/.config/gh/hosts.yml",
            format!("h.invalid:\n    user: u\n    oauth_token: {value}\n"),
        ),
        (
            "src/app/.docker/config.json",
            format!("{{\"auths\": {{\"h.invalid\": {{\"auth\": \"{value}\"}}}}}}\n"),
        ),
        (
            "src/app/package.json",
            "{\"name\": \"fx7626\"}\n".to_string(),
        ),
    ] {
        let file = path.join(file);
        std::fs::create_dir_all(file.parent().expect("fixture parent")).unwrap();
        std::fs::write(file, text).unwrap();
    }
    root
}

/// `find` walks into hidden directories, so a reader behind a glob on the
/// file name alone would print these stores with no file name. The walk is
/// refused from a plain relative root too; a name that matches no credential
/// file still runs.
#[tokio::test]
async fn find_readers_reaching_a_store_under_a_plain_relative_root_are_refused() {
    let value = context_value();
    let tree = store_tree(&value);
    let registry = default_process_registry();
    for command in [
        "find dotfiles -name '*.yml' -exec cat {} +",
        "find dotfiles -type f -exec cat {} +",
        "find src -name '*.json' -exec cat {} +",
        "find src/app -name 'config.*' -exec cat {} +",
    ] {
        let shell = super::super::shell::ShellTool::default()
            .execute_with_context(json!({"command": command}), &context_in(tree.path()))
            .await;
        assert!(!shell.success, "{command}");
        assert_eq!(
            shell.error_msg.as_deref(),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
        assert_eq!(shell.output, "", "{command}");
        let exec = ExecCommandTool::new(Arc::clone(&registry), None, None, None)
            .execute_with_context(json!({"cmd": command}), &context_in(tree.path()))
            .await;
        let text = result_text(&exec);
        assert!(text.contains(RECURSIVE_SEARCH_REFUSAL), "{command}: {text}");
        assert_no_fragment(&text, &value, command);
    }
    // The narrowed form runs and shows the ordinary file only.
    let command = "find src -name package.json -exec cat {} +";
    let shell = super::super::shell::ShellTool::default()
        .execute_with_context(json!({"command": command}), &context_in(tree.path()))
        .await;
    assert!(shell.success, "{command}: {:?}", shell.error_msg);
    assert!(
        shell.output.contains("fx7626"),
        "{command}: {:?}",
        shell.output
    );
    assert_no_fragment(&shell.output, &value, command);
    registry.shutdown_processes().await;
}
