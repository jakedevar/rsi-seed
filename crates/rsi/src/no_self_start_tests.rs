use std::path::{Path, PathBuf};

fn rust_sources(root: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read src dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("read source");
            found.push((path, text));
        }
    }
    found
}

#[test]
fn no_terminal_source_starts_a_daemon_or_a_systemd_unit() {
    let forbidden = [
        concat!("Command::new(\"", "systemctl\")"),
        concat!("Command::new(\"", "systemd-run\")"),
        concat!("Command::new(\"", "rsid\")"),
        concat!("Command::new(\"", "seedd\")"),
        concat!("Command::new(resolve_", "daemon"),
        concat!("try_auto_", "start_daemon"),
        concat!("Daemon", "Launcher"),
        concat!("Systemd", "RunCompat"),
        concat!("rs", "id", ".service"),
        concat!("rsid-", "tui"),
    ];
    let manifest = Path::new(rsi_common::manifest_dir!());
    let mut scanned = 0;
    for root in [manifest.join("src"), manifest.join("../rsi-tui-base/src")] {
        for (path, text) in rust_sources(&root) {
            scanned += 1;
            for token in forbidden {
                assert!(
                    !text.contains(token),
                    "{} names `{token}`; the terminal starts no daemon",
                    path.display()
                );
            }
        }
    }
    assert!(
        scanned > 100,
        "the scan walked both terminal crates ({scanned})"
    );
}

#[test]
fn the_launch_code_of_the_removed_routes_is_gone_from_the_binary() {
    let main = std::fs::read_to_string(Path::new(rsi_common::manifest_dir!()).join("src/main.rs"))
        .expect("read main.rs");
    for token in [
        concat!("std::process::", "Command"),
        concat!("which", "::"),
        concat!("Std", "io::"),
        concat!("process_", "group"),
    ] {
        assert!(!main.contains(token), "main.rs still names `{token}`");
    }
}

#[test]
fn the_socket_comes_only_from_the_identity_module() {
    let forbidden = [
        concat!("\"RSI", "_SOCKET\""),
        concat!("\"MOTHERSHIP", "_SOCKET\""),
        concat!("\"FLYWHEEL", "_SOCKET\""),
        concat!("\"RSI", "_DAEMON_SOCKET_PATH\""),
        concat!("identity::default_", "socket_path"),
        concat!("identity::env_with_", "legacy"),
    ];
    let manifest = Path::new(rsi_common::manifest_dir!());
    for root in [manifest.join("src"), manifest.join("../rsi-tui-base/src")] {
        for (path, text) in rust_sources(&root) {
            for token in forbidden {
                assert!(
                    !text.contains(token),
                    "{} names `{token}`; the socket is `identity::resolve_socket_path()`",
                    path.display()
                );
            }
        }
    }
    for file in ["src/main.rs", "src/prompt_processor.rs"] {
        let text = std::fs::read_to_string(manifest.join(file)).expect("read source");
        assert!(
            text.contains("identity::resolve_socket_path()"),
            "{file} does not take the socket from the identity module"
        );
    }
}

/// What a source file names when it can start a process: the daemon's own
/// program, or the program that starts units. A file that can spawn is one that
/// names a process type (`std` or `tokio` `Command`, a pty `CommandBuilder`,
/// under any alias). The rule does not follow how the value is reached: a
/// `let` that holds the program, an alias of the type or the `tokio` flavour
/// all leave the program's name as a string in the file.
fn daemon_program_beside_a_spawn(text: &str) -> Option<&'static str> {
    let spawns = [
        "process::Command",
        "process::{",
        "CommandBuilder",
        "Command::new(",
    ]
    .iter()
    .any(|token| text.contains(token));
    if !spawns {
        return None;
    }
    let programs = [
        concat!("\"", "system", "ctl", "\""),
        concat!("\"", "systemd", "-run", "\""),
        concat!("\"", "rs", "id", "\""),
        concat!("\"", "see", "dd", "\""),
    ];
    let paths = [
        concat!("/", "rs", "id", "\""),
        concat!("/", "see", "dd", "\""),
    ];
    programs
        .into_iter()
        .chain(paths)
        .find(|program| text.contains(program))
}

#[test]
fn no_terminal_source_that_can_spawn_names_a_daemon_program() {
    let manifest = Path::new(rsi_common::manifest_dir!());
    let mut scanned = 0;
    for root in [manifest.join("src"), manifest.join("../rsi-tui-base/src")] {
        for (path, text) in rust_sources(&root) {
            scanned += 1;
            assert_eq!(
                daemon_program_beside_a_spawn(&text),
                None,
                "{} can start a process and names a daemon program",
                path.display()
            );
        }
    }
    assert!(
        scanned > 100,
        "the scan walked both terminal crates ({scanned})"
    );
}

/// A planted snippet each widened pattern must catch, and one that must pass.
#[test]
fn the_spawn_rule_catches_every_way_of_reaching_a_command() {
    let seedd = concat!("seed", "d");
    let systemd_run = concat!("systemd", "-run");
    let planted = [
        format!("tokio::process::Command::new(\"{seedd}\").spawn();"),
        format!("let mut pty = CommandBuilder::new(\"{seedd}\");"),
        format!(
            "use std::process::Command as Spawn;\nlet program = \"{systemd_run}\";\nSpawn::new(program);"
        ),
        format!("let daemon = \"{seedd}\";\nlet child = std::process::Command::new(daemon);"),
        format!(
            "use std::process::{{Command, Stdio}};\nlet name = \"/usr/bin/{seedd}\";\nCommand::new(name);"
        ),
    ];
    for snippet in &planted {
        assert!(
            daemon_program_beside_a_spawn(snippet).is_some(),
            "the rule let this through:\n{snippet}"
        );
    }
    let git = "let out = std::process::Command::new(\"git\").arg(\"status\").output();";
    assert_eq!(daemon_program_beside_a_spawn(git), None);
    let prose = format!("let help = \"start {seedd} first\";");
    assert_eq!(daemon_program_beside_a_spawn(&prose), None);
}
