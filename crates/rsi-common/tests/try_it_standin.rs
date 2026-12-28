// #1666: verify try-it.sh stand-in provider resume parsing and -- option-end handling.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    // #1666: use runtime manifest_dir!() per manifest_dir_guard.rs instead of compile-time env!.
    Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("workspace root is two levels above crates/rsi-common")
        .to_path_buf()
}

// #1666, #9681: skip only in standalone 2-crate protocol exports lacking crates/seedd; fail closed in full workspaces.
fn require_standin_script() -> Option<PathBuf> {
    let script = workspace_root().join("scripts/seed/seed-env.sh");
    if script.exists() {
        return Some(script);
    }
    assert!(
        !workspace_root().join("crates/seedd").exists(),
        "shared seed-env script missing in full Seed workspace: {}",
        script.display()
    );
    None
}

// #1666: extract both delimited CLAUDE heredoc bodies without coupling to surrounding shell indentation.
fn extract_standin_bodies(script_text: &str) -> Vec<String> {
    let mut capturing: Option<String> = None;
    let mut bodies = Vec::new();
    for line in script_text.lines() {
        if let Some(mut body) = capturing.take() {
            if line == "CLAUDE" {
                bodies.push(body);
            } else {
                body.push_str(line);
                body.push('\n');
                capturing = Some(body);
            }
        } else if line.trim_end().ends_with("<<'CLAUDE'") {
            capturing = Some(String::new());
        }
    }
    assert!(
        capturing.is_none(),
        "unterminated CLAUDE heredoc in scripts/seed/seed-env.sh"
    );
    assert_eq!(
        bodies.len(),
        2,
        "expected 2 stand-in CLAUDE heredoc bodies, found {}",
        bodies.len()
    );
    for (idx, body) in bodies.iter().enumerate() {
        assert!(
            body.starts_with("#!/bin/sh\n"),
            "stand-in body #{idx} must start with #!/bin/sh"
        );
    }
    bodies
}

#[test]
fn standin_provider_resume_cases() {
    let Some(script) = require_standin_script() else {
        return;
    };
    let text = fs::read_to_string(&script)
        .unwrap_or_else(|err| panic!("read {}: {err}", script.display()));
    let bodies = extract_standin_bodies(&text);
    let temp = tempfile::tempdir().expect("create tempdir for stand-in provider check");

    const RESUME_UUID: &str = "11111111-2222-4333-8444-555555555555";
    const SECOND_UUID: &str = "22222222-3333-4444-8555-666666666666";
    // #1666: table covering single-arg, two-arg, following --model, embedded '=', and option-shaped prompt after --.
    let cases: [(&str, &[&str], &str, &str); 6] = [
        (
            "single-arg --resume=ID",
            &[
                "--print",
                "--model",
                "stand-in-model",
                "--resume=11111111-2222-4333-8444-555555555555",
                "--",
                "hello",
            ],
            RESUME_UUID,
            "stand-in-model",
        ),
        (
            "two-arg --resume ID",
            &[
                "--model",
                "two-arg-model",
                "--resume",
                RESUME_UUID,
                "--",
                "hello",
            ],
            RESUME_UUID,
            "two-arg-model",
        ),
        (
            "--resume=ID before --model",
            &[
                "--resume=22222222-3333-4444-8555-666666666666",
                "--model",
                "after-resume",
            ],
            SECOND_UUID,
            "after-resume",
        ),
        (
            "embedded '=' in --resume=ID",
            &["--resume=part1=part2"],
            "part1=part2",
            "stand-in",
        ),
        (
            "single-arg --resume=UUID ignores option-shaped prompt after --",
            &[
                "--resume=11111111-2222-4333-8444-555555555555",
                "--",
                "--resume=example",
            ],
            RESUME_UUID,
            "stand-in",
        ),
        (
            "two-arg --resume UUID ignores option-shaped prompt after --",
            &["--resume", RESUME_UUID, "--", "--resume=example"],
            RESUME_UUID,
            "stand-in",
        ),
    ];

    for (idx, body) in bodies.iter().enumerate() {
        let path = temp.path().join(format!("standin-{idx}.sh"));
        fs::write(&path, body).unwrap_or_else(|err| panic!("write {}: {err}", path.display()));

        let syntax = Command::new("/bin/sh")
            .arg("-n")
            .arg(&path)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap_or_else(|err| panic!("run /bin/sh -n on standin-{idx}: {err}"));
        assert!(
            syntax.status.success() && syntax.stderr.is_empty(),
            "standin-{idx} failed /bin/sh -n: {}",
            String::from_utf8_lossy(&syntax.stderr)
        );

        for (label, args, want_id, want_model) in cases {
            let out = Command::new("/bin/sh")
                .arg(&path)
                .args(args)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap_or_else(|err| panic!("run standin-{idx} ({label}): {err}"));
            assert!(
                out.status.success(),
                "standin-{idx} ({label}) exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8(out.stdout)
                .unwrap_or_else(|err| panic!("standin-{idx} ({label}) non-UTF-8 stdout: {err}"));
            let lines: Vec<serde_json::Value> = stdout
                .lines()
                .map(|line| {
                    serde_json::from_str(line).unwrap_or_else(|err| {
                        panic!("standin-{idx} ({label}) invalid JSON ({err}): {line}")
                    })
                })
                .collect();
            assert_eq!(
                lines.len(),
                3,
                "standin-{idx} ({label}) expected 3 NDJSON lines"
            );
            let (init, result) = (&lines[0], &lines[2]);
            assert_eq!(init["type"], "system", "standin-{idx} ({label}) init type");
            assert_eq!(
                init["subtype"], "init",
                "standin-{idx} ({label}) init subtype"
            );
            assert_eq!(
                init["session_id"], want_id,
                "standin-{idx} ({label}) init session_id"
            );
            assert_eq!(
                init["model"], want_model,
                "standin-{idx} ({label}) init model"
            );
            assert_eq!(
                result["type"], "result",
                "standin-{idx} ({label}) result type"
            );
            assert_eq!(
                result["subtype"], "success",
                "standin-{idx} ({label}) result subtype"
            );
            assert_eq!(
                result["is_error"], false,
                "standin-{idx} ({label}) result is_error"
            );
            assert_eq!(
                result["session_id"], want_id,
                "standin-{idx} ({label}) result session_id"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn optional_build_mask_handles_path_types_and_checks_inner_mount() {
    let Some(script) = require_standin_script() else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let out = Command::new("bash")
        .arg("-c")
        .arg(r#"
            set -eu
            source "$1"
            path=$2/build
            seed_optional_mask_args "$path"
            [[ ${#seed_optional_mask[@]} == 0 ]]
            seed_check_optional_mask "$path"
            mkdir "$path"
            seed_optional_mask_args "$path"
            [[ ${#seed_optional_mask[@]} == 2 && ${seed_optional_mask[0]} == --tmpfs && ${seed_optional_mask[1]} == "$path" ]]
            if ( seed_check_optional_mask "$path" ); then exit 1; fi
            stat() { printf 'tmpfs\n'; }
            mountpoint() { return 0; }
            seed_check_optional_mask "$path"
            mountpoint() { return 1; }
            if ( seed_check_optional_mask "$path" ); then exit 1; fi
            rmdir "$path"
            touch "$path"
            if ( seed_optional_mask_args "$path" ); then exit 1; fi
            if ( seed_check_optional_mask "$path" ); then exit 1; fi
            rm "$path"
            ln -s nowhere "$path"
            if ( seed_optional_mask_args "$path" ); then exit 1; fi
            if ( seed_check_optional_mask "$path" ); then exit 1; fi
            rm "$path"
            ln -s "$2" "$path"
            if ( seed_optional_mask_args "$path" ); then exit 1; fi
            if ( seed_check_optional_mask "$path" ); then exit 1; fi
        "#)
        .arg("bash")
        .arg(script)
        .arg(temp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
