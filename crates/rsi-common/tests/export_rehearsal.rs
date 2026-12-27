//! #9592: End-to-end integration tests for the Seed explicit source allowlist,
//! pure-Bash fresh-history export rehearsal script, and registry-independent
//! standalone export scanner.

#[path = "support/script.rs"]
mod script;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rsi_common::export_scan::{
    Allow, Kind, StandaloneOptions, format_standalone_report, scan_standalone_tree,
};
use rsi_common::external_report::Redactions;

fn workspace_root() -> PathBuf {
    // #9592: use runtime manifest_dir!() per manifest_dir_guard.rs (never compile-time env!).
    Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("workspace root is two levels above crates/rsi-common")
        .to_path_buf()
}

fn rehearsal_script() -> PathBuf {
    workspace_root().join("scripts/seed/rehearse-export.sh")
}

// #9627: standalone 2-crate protocol-rsi-seed workspaces omit scripts/seed/rehearse-export.sh;
// #9627: still fail closed whenever crates/seedd exists (full Rsi or rsi-seed workspace).
fn require_rehearsal_script() -> Option<PathBuf> {
    let script = rehearsal_script();
    if script.exists() {
        return Some(script);
    }
    assert!(
        !workspace_root().join("crates/seedd").exists(),
        "rehearsal script missing in full Seed workspace: {}",
        script.display()
    );
    None
}

fn run_cmd(program: &str, args: &[&str], cwd: Option<&Path>) -> Output {
    let mut cmd = Command::new(program);
    // #1650: pin UTF-8 locale explicitly on every test Command so non-UTF-8 shells cannot mask locale bugs.
    cmd.args(args)
        .env("LANG", "en_US.UTF-8")
        .env("LC_ALL", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output()
        .unwrap_or_else(|err| panic!("failed to spawn {program} {args:?}: {err}"))
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let out = run_cmd("git", args, Some(repo));
    assert!(
        out.status.success(),
        "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
        repo.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_all(repo: &Path, msg: &str) {
    git_stdout(repo, &["add", "--all"]);
    let commit = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "--no-verify",
            "-m",
            msg,
        ])
        .current_dir(repo)
        .env("LANG", "en_US.UTF-8")
        .env("LC_ALL", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .env("GIT_AUTHOR_NAME", "Seed Test")
        .env("GIT_AUTHOR_EMAIL", "seed-test@localhost")
        .env("GIT_COMMITTER_NAME", "Seed Test")
        .env("GIT_COMMITTER_EMAIL", "seed-test@localhost")
        .output()
        .expect("run synthetic git commit");
    assert!(
        commit.status.success(),
        "synthetic git commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
}

fn init_synthetic_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create synthetic source repo tempdir");
    for (rel, content) in files {
        let full = dir.path().join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(&full, content).expect("write synthetic file");
    }
    git_stdout(
        dir.path(),
        &["init", "--quiet", "--initial-branch=main", "--template="],
    );
    commit_all(dir.path(), "Synthetic seed test commit");
    dir
}

// #9592: minimal self-contained synthetic Seed workspace carrying all mandatory files and 5 Seed binary targets.
const SYNTHETIC_ALLOWLIST: &str = "\
Cargo.toml
Cargo.lock
rust-toolchain.toml
scripts/seed/try-it.sh
crates/seed-bins/
";

fn init_synthetic_seed_repo(
    extra_members: &[&str],
    extra_lock_blocks: &str,
    extra_files: &[(&str, &str)],
) -> tempfile::TempDir {
    let mut members = vec!["crates/seed-bins"];
    members.extend_from_slice(extra_members);
    let members_toml = members
        .iter()
        .map(|m| format!("    \"{m}\",\n"))
        .collect::<String>();
    let root_cargo = format!("[workspace]\nresolver = \"3\"\nmembers = [\n{members_toml}]\n");
    let root_lock = format!(
        "version = 4\n\n[[package]]\nname = \"seed-bins\"\nversion = \"0.1.0\"\n{extra_lock_blocks}"
    );
    let seed_bins_cargo = "\
[package]
name = \"seed-bins\"
version = \"0.1.0\"
edition = \"2024\"

[[bin]]
name = \"seed\"
path = \"src/main.rs\"

[[bin]]
name = \"seedd\"
path = \"src/main.rs\"

[[bin]]
name = \"seed-agent-mcp\"
path = \"src/main.rs\"

[[bin]]
name = \"seed-rpc\"
path = \"src/main.rs\"

[[bin]]
name = \"seed-turn-shim\"
path = \"src/main.rs\"
";
    let mut files: Vec<(&str, &str)> = vec![
        ("Cargo.toml", &root_cargo),
        ("Cargo.lock", &root_lock),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("scripts/seed/try-it.sh", "#!/bin/bash\nexit 0\n"),
        ("crates/seed-bins/Cargo.toml", seed_bins_cargo),
        ("crates/seed-bins/src/main.rs", "fn main() {}\n"),
    ];
    for &(path, body) in extra_files {
        files.push((path, body));
    }
    init_synthetic_repo(&files)
}

fn walk_relative_paths(
    root: &Path,
    dir: &Path,
    paths: &mut Vec<String>,
    symlinks: &mut Vec<String>,
) {
    for entry in std::fs::read_dir(dir).expect("read exported dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let rel = path.strip_prefix(root).expect("strip root");
        let ftype = entry.file_type().expect("entry file_type");
        if dir == root && rel == Path::new(".git") && ftype.is_dir() {
            continue;
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if ftype.is_symlink() {
            symlinks.push(rel_str);
            continue;
        }
        paths.push(rel_str);
        if ftype.is_dir() {
            walk_relative_paths(root, &path, paths, symlinks);
        }
    }
}

#[test]
fn fresh_export_commits_regular_root_onboarding_files() {
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let parent = tempfile::tempdir().expect("create export tempdir");
    let out = parent.path().join("seed-export");
    let output = run_cmd(
        script.to_str().expect("utf8 script path"),
        &["--out", out.to_str().expect("utf8 out path")],
        Some(&workspace_root()),
    );
    assert!(
        output.status.success(),
        "rehearse-export.sh failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    for name in ["README.md", "AGENTS.md", ".gitignore"] {
        assert!(
            out.join(name).symlink_metadata().is_ok_and(|m| m.is_file()),
            "missing or non-regular root file in export: {name}"
        );
        let entry = git_stdout(&out, &["ls-tree", "HEAD", "--", name]);
        assert!(
            entry.starts_with("100644 blob ") || entry.starts_with("100755 blob "),
            "missing or non-regular root file in export commit: {name}"
        );
    }
}

#[test]
fn fresh_history_export_rehearsal_produces_clean_single_commit_seed_repo() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let out_dir = out_parent.path().join("seed-export");

    let output = run_cmd(
        script.to_str().expect("utf8 script path"),
        &["--out", out_dir.to_str().expect("utf8 out path")],
        Some(&workspace_root()),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "rehearse-export.sh failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.trim().starts_with("rehearse-export: clean (") && stdout.contains("files, tree "),
        "unexpected clean line: {stdout}"
    );

    // #9592: verify fresh single-commit orphan Git repository invariants.
    assert_eq!(git_stdout(&out_dir, &["rev-list", "--count", "HEAD"]), "1");
    let parents_line = git_stdout(&out_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents_line.split_whitespace().count(),
        1,
        "HEAD must have zero parents: {parents_line}"
    );
    assert_eq!(
        git_stdout(&out_dir, &["symbolic-ref", "--short", "HEAD"]),
        "main"
    );
    assert!(
        git_stdout(&out_dir, &["remote"]).is_empty(),
        "exported repo must have zero remotes"
    );
    assert!(
        git_stdout(&out_dir, &["status", "--porcelain"]).is_empty(),
        "exported repo working tree must be clean"
    );
    let hooks_dir = out_dir.join(".git/hooks");
    if hooks_dir.exists() {
        let hook_count = std::fs::read_dir(&hooks_dir)
            .expect("read .git/hooks")
            .count();
        assert_eq!(hook_count, 0, "exported repo must have zero Git hooks");
    }

    // #9592: verify zero symlinks and zero forbidden non-Seed surfaces anywhere in exported tree.
    let mut exported_paths = Vec::new();
    let mut exported_symlinks = Vec::new();
    walk_relative_paths(
        &out_dir,
        &out_dir,
        &mut exported_paths,
        &mut exported_symlinks,
    );
    assert!(
        exported_symlinks.is_empty(),
        "exported tree must contain zero symlinks: {exported_symlinks:?}"
    );
    assert!(
        exported_paths.len() > 100,
        "expected full Seed source tree, got {} entries",
        exported_paths.len()
    );

    for path in &exported_paths {
        if path == "AGENTS.md" {
            assert!(out_dir.join(path).is_file());
            continue;
        }
        let first = path.split('/').next().unwrap_or("");
        assert!(
            !matches!(
                first,
                ".claude"
                    | ".agents"
                    | ".github"
                    | ".rsi"
                    | ".rsi-seed"
                    | "docs"
                    | "infra"
                    | "desktop"
                    | "remote"
                    | "TERMINAL-LANE.md"
                    | "CLAUDE.md"
                    | "GEMINI.md"
                    | "AGENTS.md"
                    | "SEED_STATE_INVENTORY.md"
            ),
            "forbidden top-level path exported: {path}"
        );
        if first == "scripts" && path != "scripts" {
            assert!(
                path == "scripts/seed" || path.starts_with("scripts/seed/"),
                "legacy script path exported outside scripts/seed/: {path}"
            );
        }
        for comp in path.split('/') {
            assert!(
                !matches!(
                    comp,
                    ".claude"
                        | ".agents"
                        | ".github"
                        | ".git"
                        | "CLAUDE.md"
                        | "GEMINI.md"
                        | "AGENTS.md"
                ),
                "forbidden path component `{comp}` exported at {path}"
            );
        }
    }

    // #9592: verify standalone registry-independent export_scan passes cleanly on exported tree
    // #9592: both with zero registry (empty redactions) and with a synthetic literal redaction.
    let zero_registry_opts = StandaloneOptions::for_seed_source_tree();
    let findings = scan_standalone_tree(&out_dir, &zero_registry_opts)
        .expect("standalone scan must not error on exported tree");
    assert_eq!(
        findings,
        Vec::new(),
        "exported tree had unexpected standalone scan findings: {findings:?}"
    );
    let clean_report = format_standalone_report(&out_dir, &findings, &zero_registry_opts)
        .expect("clean findings must format as Ok");
    assert!(
        clean_report.starts_with("export-scan: clean ("),
        "{clean_report}"
    );

    // #9592: assemble synthetic literal via concat! so this file itself never carries it verbatim.
    let with_literal_opts = StandaloneOptions::for_seed_source_tree()
        .with_redactions(Redactions::literals(vec![
            concat!("vortex", "loom9592").to_string(),
        ]))
        .with_allow(Allow::default());
    let literal_findings = scan_standalone_tree(&out_dir, &with_literal_opts)
        .expect("standalone scan with synthetic literal redaction must not error");
    assert_eq!(
        literal_findings,
        Vec::new(),
        "exported tree leaked synthetic literal redaction: {literal_findings:?}"
    );

    // #9592: verify every [workspace].members entry in exported Cargo.toml exists inside the exported tree.
    let cargo_toml_text =
        std::fs::read_to_string(out_dir.join("Cargo.toml")).expect("read exported Cargo.toml");
    let cargo_toml: toml::Value =
        toml::from_str(&cargo_toml_text).expect("parse exported Cargo.toml");
    let members = cargo_toml
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .expect("exported Cargo.toml must declare [workspace].members");
    assert!(
        !members.is_empty(),
        "exported workspace members must not be empty"
    );
    let member_strings: Vec<&str> = members
        .iter()
        .map(|v| v.as_str().expect("member string"))
        .collect();
    assert!(
        !member_strings.contains(&"crates/rsi-socket-hold")
            && !member_strings.contains(&"crates/rsi-signal"),
        "excluded non-Seed workspace members should be stripped from exported Cargo.toml: {member_strings:?}"
    );
    for member in &member_strings {
        assert!(
            out_dir.join(member).join("Cargo.toml").is_file(),
            "exported workspace member missing Cargo.toml: {member}"
        );
    }

    // #9592: verify all 5 Seed binary targets resolve in offline cargo metadata on the exported tree.
    let manifest_arg = out_dir.join("Cargo.toml");
    let meta_out = run_cmd(
        "cargo",
        &[
            "metadata",
            "--manifest-path",
            manifest_arg.to_str().expect("utf8 manifest path"),
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ],
        Some(&out_dir),
    );
    assert!(
        meta_out.status.success(),
        "cargo metadata --no-deps --offline failed on exported tree:\n{}",
        String::from_utf8_lossy(&meta_out.stderr)
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&meta_out.stdout).expect("parse cargo metadata json");
    let mut bin_names = BTreeSet::new();
    for pkg in metadata["packages"]
        .as_array()
        .expect("metadata packages array")
    {
        for target in pkg["targets"].as_array().expect("package targets array") {
            let is_bin = target["kind"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|k| k.as_str() == Some("bin")));
            if is_bin && let Some(name) = target["name"].as_str() {
                bin_names.insert(name.to_string());
            }
        }
    }
    for required_bin in [
        "seed",
        "seedd",
        "seed-agent-mcp",
        "seed-rpc",
        "seed-turn-shim",
    ] {
        assert!(
            bin_names.contains(required_bin),
            "required Seed binary target `{required_bin}` missing from exported cargo metadata; found: {bin_names:?}"
        );
    }

    // #9592: verify --check-only --out validates the exported tree cleanly in place.
    let check_out = run_cmd(
        script.to_str().expect("utf8 script path"),
        &[
            "--check-only",
            "--out",
            out_dir.to_str().expect("utf8 out path"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        check_out.status.success(),
        "rehearse-export.sh --check-only --out failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&check_out.stdout).trim(),
        stdout.trim(),
        "in-place --check-only clean line should match initial export output"
    );
}

#[test]
fn negative_planted_forbidden_file_and_bad_allowlist_fail_closed() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let src = init_synthetic_seed_repo(&[], "", &[]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let out_dir = out_parent.path().join("exported");

    let ok = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            out_dir.to_str().expect("utf8 out"),
        ],
        None,
    );
    assert!(
        ok.status.success(),
        "baseline synthetic export should pass: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    std::fs::write(out_dir.join("AGENTS.md"), "unlisted").unwrap();
    std::fs::write(out_dir.join("crates/seed-bins/AGENTS.md"), "nested").unwrap();

    // #9592: plant a forbidden .claude/secret.md inside the exported tree; both script and scanner must fail closed.
    std::fs::create_dir_all(out_dir.join(".claude")).expect("mkdir .claude");
    std::fs::write(out_dir.join(".claude/secret.md"), "internal notes\n").expect("plant secret");

    let failed = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--out",
            out_dir.to_str().expect("utf8 out"),
        ],
        None,
    );
    assert!(
        !failed.status.success(),
        "rehearse-export.sh must fail closed when .claude/secret.md is planted"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("unlisted file in exported tree: AGENTS.md"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "forbidden path component `AGENTS.md` in exported tree: crates/seed-bins/AGENTS.md"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(".claude"),
        "expected diagnostic naming .claude, got: {stderr}"
    );

    let findings = scan_standalone_tree(&out_dir, &StandaloneOptions::for_seed_source_tree())
        .expect("scanner reads planted tree");
    assert!(
        findings
            .iter()
            .any(|f| f.path == "crates/seed-bins/AGENTS.md" && f.kind == Kind::ForbiddenPath)
    );
    assert!(
        findings
            .iter()
            .any(|f| f.path == ".claude/secret.md" && f.kind == Kind::ForbiddenPath),
        "expected ForbiddenPath finding for .claude/secret.md, got: {findings:?}"
    );

    // #9592: invalid allowlist entries (traversal, leading slash, wildcard, forbidden dir) must all fail closed.
    for (label, bad_entry) in [
        ("parent_traversal", "../outside.txt\n"),
        ("leading_slash", "/etc/passwd\n"),
        ("wildcard", "crates/*\n"),
        ("forbidden_claude", ".claude/secret.md\n"),
        ("nested_agents", "crates/seed-bins/AGENTS.md\n"),
        ("agents_directory", "AGENTS.md/\n"),
        ("forbidden_docs", "docs/readme.md\n"),
    ] {
        let bad_allow = out_parent.path().join(format!("bad-{label}.txt"));
        std::fs::write(&bad_allow, bad_entry).expect("write bad allowlist");
        let res = run_cmd(
            script.to_str().expect("utf8 script"),
            &[
                "--repo",
                src.path().to_str().expect("utf8 src"),
                "--allowlist",
                bad_allow.to_str().expect("utf8 bad allow"),
                "--check-only",
            ],
            None,
        );
        assert!(
            !res.status.success(),
            "allowlist case `{label}` must fail closed"
        );
        let msg = String::from_utf8_lossy(&res.stderr);
        assert!(
            msg.contains("invalid allowlist"),
            "expected clear allowlist diagnostic for `{label}`, got: {msg}"
        );
    }
}

#[cfg(unix)]
#[test]
fn negative_planted_symlink_fails_closed() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let src = init_synthetic_seed_repo(&[], "", &[]);
    // #9592: commit a symlink inside an allowlisted crate directory and confirm export fails closed.
    std::os::unix::fs::symlink(
        "/etc/hosts",
        src.path().join("crates/seed-bins/escape_link"),
    )
    .expect("create symlink in synthetic repo");
    commit_all(src.path(), "Add symlink");

    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let out_dir = out_parent.path().join("exported");

    let res = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            out_dir.to_str().expect("utf8 out"),
        ],
        None,
    );
    assert!(
        !res.status.success(),
        "rehearse-export.sh must refuse committed symlink in allowlisted path"
    );
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        stderr.contains("symlink"),
        "expected symlink diagnostic, got: {stderr}"
    );
    assert!(
        !out_dir.exists(),
        "failed export must not create --out directory or commit history"
    );

    // #9592: standalone scanner must also flag any symlink planted directly in a tree.
    let findings = scan_standalone_tree(src.path(), &StandaloneOptions::for_seed_source_tree())
        .expect("scan synthetic tree with symlink");
    assert!(
        findings
            .iter()
            .any(|f| f.path == "crates/seed-bins/escape_link" && f.kind == Kind::Symlink),
        "expected Kind::Symlink finding, got: {findings:?}"
    );
}

#[test]
fn negative_planted_fake_token_and_personal_path_fail_closed() {
    // #9592: assemble synthetic leak strings via concat! so this test source carries no raw secrets.
    let fake_pem = concat!(
        "-----BEGIN ",
        "PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END ",
        "PRIVATE KEY-----"
    );
    let fake_ant = concat!("sk-ant-", "api03-FakeLeakedToken9876543210");
    let fake_proj = concat!("sk-proj-", "FakeOpenAiProjectKey123456");
    let fake_ghp = concat!("ghp_", "AbCdEfGhIjKlMnOpQrStUvWx012345");
    let fake_gh_pat = concat!("github_pat_", "11ABCDEFG0abcdefghijklmnopqrstuv");
    let fake_akia = concat!("AKIA", "IOSFODNN7EXAMPLE");
    let fake_unix_home = concat!("/", "home", "/alice/private-notes/secret.txt");
    let fake_mac_home = concat!("/", "Users", "/bob/private-notes/secret.txt");
    let fake_old_state = format!(
        "~/{}/{}",
        rsi_common::identity::old_harness::HOME_DIR_NAME,
        rsi_common::identity::old_harness::HOME_MARKERS[0]
    );
    let cases = [
        (
            "pem_private_key",
            format!("pub const PEM: &str = \"{fake_pem}\";\n"),
            fake_pem,
            "secret or private key",
            Kind::SecretToken,
        ),
        (
            "sk_ant_token",
            format!("pub const TOKEN: &str = \"{fake_ant}\";\n"),
            fake_ant,
            "secret or private key",
            Kind::SecretToken,
        ),
        (
            "sk_proj_token",
            format!("pub const TOKEN: &str = \"{fake_proj}\";\n"),
            fake_proj,
            "secret or private key",
            Kind::SecretToken,
        ),
        (
            "ghp_token",
            format!("pub const TOKEN: &str = \"{fake_ghp}\";\n"),
            fake_ghp,
            "secret or private key",
            Kind::SecretToken,
        ),
        (
            "github_pat_token",
            format!("pub const TOKEN: &str = \"{fake_gh_pat}\";\n"),
            fake_gh_pat,
            "secret or private key",
            Kind::SecretToken,
        ),
        (
            "akia_key_id",
            format!("pub const TOKEN: &str = \"{fake_akia}\";\n"),
            fake_akia,
            "secret or private key",
            Kind::SecretToken,
        ),
        (
            "unix_personal_path",
            format!("pub const PATH: &str = \"{fake_unix_home}\";\n"),
            fake_unix_home,
            "personal path",
            Kind::PersonalPath,
        ),
        (
            "macos_personal_path",
            format!("pub const PATH: &str = \"{fake_mac_home}\";\n"),
            fake_mac_home,
            "personal path",
            Kind::PersonalPath,
        ),
        (
            "old_harness_local_state_path",
            format!("pub const OLD_DB: &str = \"{fake_old_state}\";\n"),
            fake_old_state.as_str(),
            "local state or harness reference",
            Kind::OldHarnessLeak,
        ),
    ];

    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    for (label, rust_body, secret_value, expected_diag, expected_kind) in cases {
        let src = init_synthetic_seed_repo(&[], "", &[("crates/seed-bins/src/lib.rs", &rust_body)]);
        let out_parent = tempfile::tempdir().expect("create export tempdir");
        let allow_file = out_parent.path().join("allowlist.txt");
        std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
        // #9592: verify a failed --out rehearsal leaves zero committed --out/.git history for both new and pre-existing empty dirs.
        let new_out_dir = out_parent.path().join("exported-new");
        let empty_out_dir = out_parent.path().join("exported-empty");
        std::fs::create_dir(&empty_out_dir).expect("create pre-existing empty out dir");

        for (mode_label, out_dir) in [("new_out", &new_out_dir), ("empty_out", &empty_out_dir)] {
            let res = run_cmd(
                script.to_str().expect("utf8 script"),
                &[
                    "--repo",
                    src.path().to_str().expect("utf8 src"),
                    "--allowlist",
                    allow_file.to_str().expect("utf8 allow"),
                    "--out",
                    out_dir.to_str().expect("utf8 out"),
                ],
                None,
            );
            assert!(
                !res.status.success(),
                "rehearse-export.sh must fail closed for `{label}` ({mode_label})"
            );
            let stderr = String::from_utf8_lossy(&res.stderr);
            assert!(
                stderr.contains(expected_diag),
                "expected diagnostic `{expected_diag}` for `{label}` ({mode_label}), got: {stderr}"
            );
            assert!(
                !stderr.contains(secret_value),
                "rehearsal diagnostic must never print leaked value for `{label}`: {stderr}"
            );
            assert!(
                !out_dir.join(".git").exists(),
                "failed --out rehearsal must leave zero committed .git history for `{label}` ({mode_label})"
            );
        }
        assert!(
            !new_out_dir.exists(),
            "failed --out rehearsal must not create new --out directory for `{label}`"
        );
        assert_eq!(
            std::fs::read_dir(&empty_out_dir)
                .expect("read empty out dir")
                .count(),
            0,
            "failed --out rehearsal must leave pre-existing empty --out directory empty for `{label}`"
        );

        let opts = StandaloneOptions::for_seed_source_tree();
        let findings = scan_standalone_tree(src.path(), &opts)
            .expect("standalone scanner reads synthetic leak repo");
        assert!(
            findings
                .iter()
                .any(|f| f.path == "crates/seed-bins/src/lib.rs" && f.kind == expected_kind),
            "expected `{expected_kind:?}` for `{label}`, got: {findings:?}"
        );
        let report_err = format_standalone_report(src.path(), &findings, &opts)
            .expect_err("standalone report must refuse leak");
        assert!(
            !report_err.contains(secret_value),
            "standalone report must never print leaked value for `{label}`: {report_err}"
        );
    }

    // #9592: confirm standalone scan also catches configured project identifiers without printing them.
    let project_name = concat!("vortex", "loom9592");
    let proj_src = init_synthetic_repo(&[(
        "notes.md",
        &format!("internal reference to {project_name}\n"),
    )]);
    let mut proj_redactions = Redactions::default();
    proj_redactions.add_project(project_name, None, &[]);
    let proj_opts = StandaloneOptions::for_seed_source_tree().with_redactions(proj_redactions);
    let proj_findings =
        scan_standalone_tree(proj_src.path(), &proj_opts).expect("scan synthetic project leak");
    assert!(
        proj_findings
            .iter()
            .any(|f| f.path == "notes.md" && f.kind == Kind::ProjectName),
        "expected Kind::ProjectName finding, got: {proj_findings:?}"
    );
    let proj_err = format_standalone_report(proj_src.path(), &proj_findings, &proj_opts)
        .expect_err("project identifier leak must fail closed");
    assert!(
        !proj_err.contains(project_name),
        "project identifier leaked in report: {proj_err}"
    );
}

#[test]
fn excluded_workspace_members_are_stripped_deterministically_from_manifest_and_lockfile() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let extra_lock = "\n[[package]]\nname = \"desktop-app\"\nversion = \"0.1.0\"\n";
    let src = init_synthetic_seed_repo(
        &["desktop/app"],
        extra_lock,
        &[
            (
                "desktop/app/Cargo.toml",
                "[package]\nname = \"desktop-app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("desktop/app/src/lib.rs", "pub fn desktop() {}\n"),
        ],
    );
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let out_dir = out_parent.path().join("exported");

    let res = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            out_dir.to_str().expect("utf8 out"),
        ],
        None,
    );
    assert!(
        res.status.success(),
        "synthetic workspace export should pass:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(
        !out_dir.join("desktop").exists(),
        "excluded desktop/ directory must not exist in exported tree"
    );
    let rewritten_toml =
        std::fs::read_to_string(out_dir.join("Cargo.toml")).expect("read rewritten Cargo.toml");
    assert!(
        rewritten_toml.contains("crates/seed-bins"),
        "{rewritten_toml}"
    );
    assert!(!rewritten_toml.contains("desktop/app"), "{rewritten_toml}");

    let rewritten_lock =
        std::fs::read_to_string(out_dir.join("Cargo.lock")).expect("read rewritten Cargo.lock");
    assert!(
        rewritten_lock.contains("name = \"seed-bins\""),
        "{rewritten_lock}"
    );
    assert!(
        !rewritten_lock.contains("name = \"desktop-app\""),
        "{rewritten_lock}"
    );
}

#[test]
fn regression_incomplete_license_only_repo_rejected_by_check_only() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    // #9592: Codex review fix #2 — --check-only must reject incomplete exports containing only LICENSE.
    let incomplete = init_synthetic_repo(&[("LICENSE", "AGPL-3.0-only\n")]);

    // #9592: rejected against the real Seed allowlist (bidirectional completeness failure).
    let res_default = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--check-only",
            "--out",
            incomplete.path().to_str().expect("utf8 incomplete"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        !res_default.status.success(),
        "incomplete LICENSE-only repo must be rejected by --check-only with default allowlist"
    );
    let stderr_default = String::from_utf8_lossy(&res_default.stderr);
    assert!(
        stderr_default.contains("missing from exported tree"),
        "expected missing-file completeness diagnostic, got: {stderr_default}"
    );

    // #9592: rejected even against a narrowed LICENSE-only allowlist (mandatory Seed workspace files).
    let narrow_parent = tempfile::tempdir().expect("create narrow allowlist tempdir");
    let narrow_allow = narrow_parent.path().join("license-only.txt");
    std::fs::write(&narrow_allow, "LICENSE\n").expect("write license-only allowlist");
    let res_narrow = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--allowlist",
            narrow_allow.to_str().expect("utf8 allow"),
            "--check-only",
            "--out",
            incomplete.path().to_str().expect("utf8 incomplete"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        !res_narrow.status.success(),
        "incomplete LICENSE-only repo must also fail mandatory Seed workspace check"
    );
    let stderr_narrow = String::from_utf8_lossy(&res_narrow.stderr);
    assert!(
        stderr_narrow.contains("mandatory Seed workspace file missing"),
        "expected mandatory workspace diagnostic, got: {stderr_narrow}"
    );
}

#[test]
fn regression_cfg_any_test_with_credential_or_personal_path_is_flagged() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    // #9592: Codex review fix #3 — #[cfg(any(test, unix))] compiles in real production builds and must never be exempted.
    let fake_tok = concat!("sk-ant-", "api03-CfgAnyUnixProdSecret12345");
    let fake_home = concat!("/", "home", "/alice/cfg-any-prod-leak");

    for (label, item_src, secret, expected_diag, expected_kind) in [
        (
            "cfg_any_unix_token",
            format!(
                "#[cfg(any(test, unix))]\npub fn unix_prod() -> &'static str {{\n    \"{fake_tok}\"\n}}\n"
            ),
            fake_tok,
            "secret or private key",
            Kind::SecretToken,
        ),
        (
            "cfg_any_unix_personal_path",
            format!(
                "#[cfg(any(test, unix))]\npub fn unix_path() -> &'static str {{\n    \"{fake_home}\"\n}}\n"
            ),
            fake_home,
            "personal path",
            Kind::PersonalPath,
        ),
    ] {
        let src = init_synthetic_seed_repo(&[], "", &[("crates/seed-bins/src/lib.rs", &item_src)]);
        let out_parent = tempfile::tempdir().expect("create export tempdir");
        let allow_file = out_parent.path().join("allowlist.txt");
        std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
        let out_dir = out_parent.path().join("exported");

        let res = run_cmd(
            script.to_str().expect("utf8 script"),
            &[
                "--repo",
                src.path().to_str().expect("utf8 src"),
                "--allowlist",
                allow_file.to_str().expect("utf8 allow"),
                "--out",
                out_dir.to_str().expect("utf8 out"),
            ],
            None,
        );
        assert!(
            !res.status.success(),
            "rehearse-export.sh must flag {label} under #[cfg(any(test, unix))]"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains(expected_diag),
            "expected `{expected_diag}` for {label}, got: {stderr}"
        );
        assert!(
            !stderr.contains(secret),
            "secret leaked in stderr for {label}: {stderr}"
        );
        assert!(
            !out_dir.exists(),
            "failed export for {label} must not publish --out"
        );

        let findings = scan_standalone_tree(src.path(), &StandaloneOptions::for_seed_source_tree())
            .expect("scan synthetic cfg(any) tree");
        assert!(
            findings
                .iter()
                .any(|f| f.path == "crates/seed-bins/src/lib.rs" && f.kind == expected_kind),
            "export_scan must flag {label} as {expected_kind:?}, got: {findings:?}"
        );
    }
}

#[test]
fn regression_forbidden_literal_and_credential_in_filename_are_redacted_in_report() {
    // #9592: Codex review fix #4 — matched literals and credentials in filenames must be flagged AND redacted from diagnostics.
    let forbidden_lit = concat!("obsidian", "nexus9592");
    let cred_token = concat!("ghp_", "FilenameLeakedSecret0123456789");
    let dir = tempfile::tempdir().expect("create filename redaction tempdir");
    std::fs::create_dir_all(dir.path().join("sub")).expect("mkdir sub");
    std::fs::write(
        dir.path().join(format!("sub/{forbidden_lit}_cfg.txt")),
        "clean body\n",
    )
    .expect("write forbidden literal filename");
    std::fs::write(
        dir.path().join(format!("sub/{cred_token}.txt")),
        "clean body\n",
    )
    .expect("write credential filename");

    let opts = StandaloneOptions::for_seed_source_tree()
        .with_redactions(Redactions::literals(vec![forbidden_lit.to_string()]));
    let findings = scan_standalone_tree(dir.path(), &opts).expect("scan filename redaction tree");
    assert!(
        findings
            .iter()
            .any(|f| f.path == "sub/[REDACTED-NAME]" && f.kind == Kind::ProjectName),
        "expected redacted ProjectName finding, got: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f.path == "sub/[REDACTED-NAME]" && f.kind == Kind::SecretToken),
        "expected redacted SecretToken finding, got: {findings:?}"
    );

    let err = format_standalone_report(dir.path(), &findings, &opts)
        .expect_err("format_standalone_report must refuse filename leaks");
    assert!(
        !err.contains(forbidden_lit),
        "forbidden literal disclosed in format_standalone_report: {err}"
    );
    assert!(
        !err.contains(cred_token),
        "credential token disclosed in format_standalone_report: {err}"
    );
}

#[cfg(unix)]
#[test]
fn regression_symlinked_dot_git_and_quoted_git_paths_are_rejected() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    // #9592: Codex review fix #5 — symlinked .git must fail closed in both rehearse-export.sh and export_scan.
    let src = init_synthetic_seed_repo(&[], "", &[]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let out_dir = out_parent.path().join("exported");

    let ok = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            out_dir.to_str().expect("utf8 out"),
        ],
        None,
    );
    assert!(
        ok.status.success(),
        "baseline synthetic export should pass: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // #9592: move .git outside the exported tree and replace .git with a symlink to it.
    let external_git = out_parent.path().join("external-git-dir");
    std::fs::rename(out_dir.join(".git"), &external_git).expect("move .git out");
    std::os::unix::fs::symlink(&external_git, out_dir.join(".git")).expect("symlink .git");

    let check_res = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--out",
            out_dir.to_str().expect("utf8 out"),
        ],
        None,
    );
    assert!(
        !check_res.status.success(),
        "rehearse-export.sh --check-only must reject symlinked .git"
    );
    let check_stderr = String::from_utf8_lossy(&check_res.stderr);
    assert!(
        check_stderr.contains("symlinked .git"),
        "expected symlinked .git diagnostic, got: {check_stderr}"
    );

    let findings = scan_standalone_tree(&out_dir, &StandaloneOptions::for_seed_source_tree())
        .expect("standalone scanner reads tree with symlinked .git");
    assert!(
        findings
            .iter()
            .any(|f| f.path == ".git" && f.kind == Kind::Symlink),
        "export_scan must flag symlinked .git as Kind::Symlink, got: {findings:?}"
    );

    // #9592: also confirm Git-quoted path (filename containing a tab) under an allowlisted dir fails closed.
    let quoted_src = init_synthetic_seed_repo(&[], "", &[]);
    std::fs::write(
        quoted_src.path().join("crates/seed-bins/quoted\tfile.txt"),
        "hello\n",
    )
    .expect("write tab-containing filename");
    commit_all(quoted_src.path(), "Add git-quoted filename");
    let quoted_out = out_parent.path().join("quoted-exported");
    let quoted_res = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            quoted_src.path().to_str().expect("utf8 quoted src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            quoted_out.to_str().expect("utf8 quoted out"),
        ],
        None,
    );
    assert!(
        !quoted_res.status.success(),
        "rehearse-export.sh must refuse Git-quoted path inside allowlisted directory"
    );
    let quoted_stderr = String::from_utf8_lossy(&quoted_res.stderr);
    assert!(
        quoted_stderr.contains("quoted/control-char path"),
        "expected quoted path diagnostic, got: {quoted_stderr}"
    );
    assert!(
        !quoted_out.exists(),
        "failed export for Git-quoted path must not create --out"
    );
}

#[test]
fn regression_one_line_cfg_all_test_followed_by_cfg_any_prod_is_flagged() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    // #9592: Round-2 Codex review — a single-line #[cfg(all(test, unix))] fn fixture() {} must not
    // #9592: leave pending_test armed and suppress a subsequent #[cfg(any(test, unix))] prod item.
    let fake_tok = concat!("sk-ant-", "api03-OneLineCfgFollowLeak987654");
    let fake_home = concat!("/", "home", "/alice/one-line-cfg-follow-leak");
    let rust_src = format!(
        "#[cfg(all(test, unix))] fn fixture() {{}}\n\
         #[cfg(any(test, unix))]\n\
         pub fn prod() -> (&'static str, &'static str) {{\n\
             (\"{fake_tok}\", \"{fake_home}\")\n\
         }}\n"
    );
    let src = init_synthetic_seed_repo(&[], "", &[("crates/seed-bins/src/lib.rs", &rust_src)]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let out_dir = out_parent.path().join("exported");

    let res = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            out_dir.to_str().expect("utf8 out"),
        ],
        None,
    );
    assert!(
        !res.status.success(),
        "rehearse-export.sh must flag #[cfg(any(test, unix))] prod item after one-line #[cfg(all(test, unix))] fn"
    );
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        stderr.contains("secret or private key") && stderr.contains("personal path"),
        "expected both secret and personal-path diagnostics, got: {stderr}"
    );
    assert!(
        !stderr.contains(fake_tok) && !stderr.contains("alice"),
        "leaked raw value in stderr: {stderr}"
    );
    assert!(
        !out_dir.exists(),
        "failed export must not create --out or commit history"
    );

    let findings = scan_standalone_tree(src.path(), &StandaloneOptions::for_seed_source_tree())
        .expect("scan synthetic one-line cfg repo");
    assert!(
        findings
            .iter()
            .any(|f| f.path == "crates/seed-bins/src/lib.rs" && f.kind == Kind::SecretToken),
        "expected Kind::SecretToken finding, got: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f.path == "crates/seed-bins/src/lib.rs" && f.kind == Kind::PersonalPath),
        "expected Kind::PersonalPath finding, got: {findings:?}"
    );
}

#[test]
fn regression_relative_home_username_is_redacted_in_rust_and_shell_diagnostics() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    // #9592: Round-2 Codex review — relative home/<user>/ paths must be redacted in both Rust reports and rehearse-export.sh stderr.
    let rel_home_file = concat!("home/", "alice/notes.txt");
    let src = init_synthetic_seed_repo(&[], "", &[(rel_home_file, "clean body\n")]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    let allow_with_home = format!("{SYNTHETIC_ALLOWLIST}{rel_home_file}\n");
    std::fs::write(&allow_file, allow_with_home).expect("write allowlist with relative home path");
    let out_dir = out_parent.path().join("exported");

    // #9592: 1) rehearse-export.sh hygiene scan must reject home/<user>/ and redact the username in stderr.
    let res = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            out_dir.to_str().expect("utf8 out"),
        ],
        None,
    );
    assert!(
        !res.status.success(),
        "rehearse-export.sh must fail closed on relative home/<user>/ path"
    );
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        stderr.contains("home/[REDACTED-NAME]/notes.txt") && stderr.contains("personal path"),
        "expected redacted relative home diagnostic, got: {stderr}"
    );
    assert!(
        !stderr.contains("alice"),
        "username disclosed in rehearse-export.sh stderr: {stderr}"
    );

    // #9592: 2) unlisted relative home/<user>/ planted in --check-only --out must also redact username in stderr.
    let clean_allow = out_parent.path().join("clean-allowlist.txt");
    std::fs::write(&clean_allow, SYNTHETIC_ALLOWLIST).expect("write clean allowlist");
    let clean_out = out_parent.path().join("clean-exported");
    let ok = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            clean_allow.to_str().expect("utf8 clean allow"),
            "--out",
            clean_out.to_str().expect("utf8 clean out"),
        ],
        None,
    );
    assert!(
        ok.status.success(),
        "clean synthetic export should succeed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    std::fs::create_dir_all(clean_out.join(concat!("home/", "alice"))).expect("mkdir home/alice");
    std::fs::write(clean_out.join(rel_home_file), "planted\n").expect("write planted file");
    let check_res = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--allowlist",
            clean_allow.to_str().expect("utf8 clean allow"),
            "--check-only",
            "--out",
            clean_out.to_str().expect("utf8 clean out"),
        ],
        None,
    );
    assert!(
        !check_res.status.success(),
        "--check-only must reject planted relative home/<user>/ file"
    );
    let check_stderr = String::from_utf8_lossy(&check_res.stderr);
    assert!(
        check_stderr.contains("home/[REDACTED-NAME]"),
        "expected redacted unlisted home path in stderr, got: {check_stderr}"
    );
    assert!(
        !check_stderr.contains("alice"),
        "username disclosed in --check-only stderr: {check_stderr}"
    );

    // #9592: 3) Rust standalone scan and format_standalone_report must also flag and redact home/<user>/.
    let opts = StandaloneOptions::for_seed_source_tree();
    let findings = scan_standalone_tree(&clean_out, &opts).expect("scan tree with home/<user>");
    assert!(
        findings
            .iter()
            .any(|f| f.path == "home/[REDACTED-NAME]/notes.txt" && f.kind == Kind::PersonalPath),
        "expected redacted PersonalPath finding, got: {findings:?}"
    );
    let report = format_standalone_report(&clean_out, &findings, &opts)
        .expect_err("format_standalone_report must refuse relative home/<user>/");
    assert!(
        !report.contains("alice"),
        "username disclosed in format_standalone_report: {report}"
    );
}

#[cfg(unix)]
#[test]
fn regression_atomic_sibling_publish_and_targets_scoped_awk_parser() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    // #9592: Round-2 Codex review — verify atomic sibling publication leaves zero staging leftovers
    // #9592: for pre-existing empty --out, and verify the no-jq awk parser ignores decoy descriptions.
    let src = init_synthetic_seed_repo(&[], "", &[]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let pre_empty_out = out_parent.path().join("pre-existing-empty");
    std::fs::create_dir(&pre_empty_out).expect("create pre-existing empty --out");

    let ok = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            pre_empty_out.to_str().expect("utf8 pre-empty out"),
        ],
        None,
    );
    assert!(
        ok.status.success(),
        "atomic publish into pre-existing empty --out must succeed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(
        git_stdout(&pre_empty_out, &["rev-list", "--count", "HEAD"]),
        "1"
    );
    for entry in std::fs::read_dir(out_parent.path()).expect("read out_parent") {
        let name = entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        assert!(
            !name.starts_with(".rehearse-export-stage."),
            "leftover sibling staging dir found: {name}"
        );
    }

    // #9592: craft a synthetic workspace missing `seed-turn-shim` while putting a spoofed
    // #9592: `"kind":["bin"],"name":"seed-turn-shim"` string inside package.description, and run without jq on PATH.
    let decoy_cargo = "\
[package]
name = \"seed-bins\"
version = \"0.1.0\"
edition = \"2024\"
description = \"decoy \\\"kind\\\":[\\\"bin\\\"],\\\"name\\\":\\\"seed-turn-shim\\\"\"

[[bin]]
name = \"seed\"
path = \"src/main.rs\"

[[bin]]
name = \"seedd\"
path = \"src/main.rs\"

[[bin]]
name = \"seed-agent-mcp\"
path = \"src/main.rs\"

[[bin]]
name = \"seed-rpc\"
path = \"src/main.rs\"
";
    let decoy_src = init_synthetic_repo(&[
        (
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/seed-bins\"]\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"seed-bins\"\nversion = \"0.1.0\"\n",
        ),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("scripts/seed/try-it.sh", "#!/bin/bash\nexit 0\n"),
        ("crates/seed-bins/Cargo.toml", decoy_cargo),
        ("crates/seed-bins/src/main.rs", "fn main() {}\n"),
    ]);

    // #9592: build a jq-free shim PATH by symlinking only the required POSIX/git/cargo tools.
    let shim_bin = out_parent.path().join("no-jq-bin");
    std::fs::create_dir(&shim_bin).expect("mkdir no-jq-bin");
    for tool in [
        "awk", "basename", "cargo", "cat", "dirname", "env", "find", "git", "grep", "mkdir",
        "mktemp", "mv", "pwd", "rm", "rmdir", "rustc", "sed", "sh", "sort", "tar", "tr", "wc",
    ] {
        let which_out = run_cmd("which", &[tool], None);
        assert!(
            which_out.status.success(),
            "required tool `{tool}` not found on host PATH"
        );
        let target = String::from_utf8_lossy(&which_out.stdout)
            .trim()
            .to_string();
        std::os::unix::fs::symlink(target, shim_bin.join(tool))
            .unwrap_or_else(|e| panic!("symlink {tool}: {e}"));
    }

    let decoy_out = out_parent.path().join("decoy-out");
    let decoy_res = Command::new(&script)
        .args([
            "--repo",
            decoy_src.path().to_str().expect("utf8 decoy src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            decoy_out.to_str().expect("utf8 decoy out"),
        ])
        .env("PATH", &shim_bin)
        .env("LANG", "en_US.UTF-8")
        .env("LC_ALL", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run rehearse-export.sh without jq");
    assert!(
        !decoy_res.status.success(),
        "no-jq awk parser must not accept spoofed binary name inside package.description"
    );
    let decoy_stderr = String::from_utf8_lossy(&decoy_res.stderr);
    assert!(
        decoy_stderr.contains("seed-turn-shim"),
        "expected missing seed-turn-shim diagnostic from no-jq awk parser, got: {decoy_stderr}"
    );
    assert!(
        !decoy_out.exists(),
        "failed decoy export must not create --out"
    );
}

#[test]
fn regression_compile_time_include_closure_refuses_missing_and_escaping_targets() {
    // #9627: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let out_parent = tempfile::tempdir().expect("create include closure tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");

    // #9627: valid crate-local single-line, multi-line, and indented line-continuation includes pass
    // #9627: while comment/string-literal mentions are ignored.
    let valid_lib = concat!(
        "//! Doc example mention: include_str!(\"../does-not-exist.txt\")\n",
        "/* Block comment mention: include_bytes!(\"../also-missing.bin\") */\n",
        "pub const SAMPLE_CODE: &str = \"include_str!(\\\"../string-literal-only.txt\\\")\";\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    const OK_ONE: &str = include_str!(\"../fixtures/ok.txt\");\n",
        "    const OK_MULTI: &[u8] = include_bytes!(\n",
        "        // inline comment inside macro invocation\n",
        "        \"../fixtures/ok.txt\",\n",
        "    );\n",
        "    const OK_CONT: &str = include_str!(\"../fixtures/\\\n",
        "        \n",
        "        ok.txt\");\n",
        "    #[test]\n",
        "    fn uses_fixtures() {\n",
        "        assert!(!OK_ONE.is_empty() && !OK_MULTI.is_empty() && !OK_CONT.is_empty());\n",
        "    }\n",
        "}\n",
    );
    let valid_src = init_synthetic_seed_repo(
        &[],
        "",
        &[
            ("crates/seed-bins/src/lib.rs", valid_lib),
            ("crates/seed-bins/fixtures/ok.txt", "fixture-ok\n"),
        ],
    );
    let valid_out = out_parent.path().join("valid-out");
    let valid_res = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            valid_src.path().to_str().expect("utf8 valid src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            valid_out.to_str().expect("utf8 valid out"),
        ],
        None,
    );
    assert!(
        valid_res.status.success(),
        "valid crate-local include_str!/include_bytes! must pass:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&valid_res.stdout),
        String::from_utf8_lossy(&valid_res.stderr)
    );

    // #9627: in-place --check-only --out must refuse compile-time includes into .git (even when .git/HEAD exists on disk).
    let saved_lib = std::fs::read_to_string(valid_out.join("crates/seed-bins/src/lib.rs"))
        .expect("read exported lib.rs");
    for (git_label, git_inc) in [
        ("git_head_from_root", "../../../.git/HEAD"),
        ("git_component_nested", "../../.git/HEAD"),
    ] {
        std::fs::write(
            valid_out.join("crates/seed-bins/src/lib.rs"),
            format!(
                "#[cfg(test)]\nmod tests {{\n    const G: &str = include_str!(\"{git_inc}\");\n}}\n"
            ),
        )
        .expect("plant .git include in exported lib.rs");
        let git_check = run_cmd(
            script.to_str().expect("utf8 script"),
            &[
                "--allowlist",
                allow_file.to_str().expect("utf8 allow"),
                "--check-only",
                "--out",
                valid_out.to_str().expect("utf8 valid out"),
            ],
            None,
        );
        assert!(
            !git_check.status.success(),
            "--check-only --out must fail closed for `{git_label}`"
        );
        let git_stderr = String::from_utf8_lossy(&git_check.stderr);
        assert!(
            git_stderr.contains("forbidden .git path"),
            "expected forbidden .git path diagnostic for `{git_label}`, got: {git_stderr}"
        );
    }
    std::fs::write(valid_out.join("crates/seed-bins/src/lib.rs"), saved_lib)
        .expect("restore exported lib.rs");

    // #9627: removing the included fixture after export causes --check-only --out to fail closed.
    std::fs::remove_file(valid_out.join("crates/seed-bins/fixtures/ok.txt"))
        .expect("remove exported fixture");
    let post_delete = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--out",
            valid_out.to_str().expect("utf8 valid out"),
        ],
        None,
    );
    assert!(
        !post_delete.status.success(),
        "--check-only --out must fail closed when an included fixture is removed"
    );
    assert!(
        String::from_utf8_lossy(&post_delete.stderr)
            .contains("compile-time include target missing"),
        "expected missing include diagnostic, got: {}",
        String::from_utf8_lossy(&post_delete.stderr)
    );

    // #9627: refuse single-line missing include_str!, multi-line missing include_str! inside #[cfg(test)],
    // #9627: indented Rust line-continuation escapes, and .. traversal escaping the export root.
    let bad_cases = [
        (
            "single_line_missing",
            "#[cfg(test)]\nmod tests {\n    const X: &str = include_str!(\"../fixtures/missing_one.txt\");\n}\n",
            "compile-time include target missing",
            "missing_one.txt",
        ),
        (
            "multi_line_missing",
            "#[cfg(test)]\nmod tests {\n    const X: &str = include_str!(\n        \"../fixtures/missing_multi.txt\"\n    );\n}\n",
            "compile-time include target missing",
            "missing_multi.txt",
        ),
        (
            "escape_root",
            "#[cfg(test)]\nmod tests {\n    const X: &str = include_str!(\"../../../../outside.txt\");\n}\n",
            "compile-time include escapes export root",
            "outside.txt",
        ),
        (
            "line_continuation_indented_escape",
            "#[cfg(test)]\nmod tests {\n    const X: &str = include_str!(\"crates/\\\n        ../../../../../outside.txt\");\n}\n",
            "compile-time include escapes export root",
            "outside.txt",
        ),
        (
            "line_continuation_leading_escape",
            "#[cfg(test)]\nmod tests {\n    const X: &str = include_str!(\"\\\n        ../../../../outside.txt\");\n}\n",
            "compile-time include escapes export root",
            "outside.txt",
        ),
    ];
    for (label, rust_body, expected_kind, expected_target) in bad_cases {
        let src = init_synthetic_seed_repo(&[], "", &[("crates/seed-bins/src/lib.rs", rust_body)]);
        let bad_out = out_parent.path().join(format!("bad-{label}"));
        let res = run_cmd(
            script.to_str().expect("utf8 script"),
            &[
                "--repo",
                src.path().to_str().expect("utf8 src"),
                "--allowlist",
                allow_file.to_str().expect("utf8 allow"),
                "--out",
                bad_out.to_str().expect("utf8 bad out"),
            ],
            None,
        );
        assert!(
            !res.status.success(),
            "rehearse-export.sh must fail closed for `{label}`"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains(expected_kind) && stderr.contains(expected_target),
            "expected `{expected_kind}` and `{expected_target}` for `{label}`, got: {stderr}"
        );
        assert!(
            !bad_out.exists(),
            "failed export for `{label}` must not create --out"
        );
    }
}

// #9627: copy a crate directory into a clean staging root, skipping target/ and local agent docs,
// #9627: while failing closed if any symlink is encountered.
fn stage_clean_crate(src_root: &Path, dst_root: &Path, rel_dir: &str) {
    let src_dir = src_root.join(rel_dir);
    let dst_dir = dst_root.join(rel_dir);
    std::fs::create_dir_all(&dst_dir).expect("create staged crate dir");
    for entry in std::fs::read_dir(&src_dir).expect("read crate dir") {
        let entry = entry.expect("crate dir entry");
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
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
        let child_rel = format!("{rel_dir}/{name_str}");
        if ftype.is_dir() {
            stage_clean_crate(src_root, dst_root, &child_rel);
        } else if ftype.is_file() {
            std::fs::copy(entry.path(), dst_root.join(&child_rel)).expect("copy crate file");
        }
    }
}

// #9627: normalize dirname(src_rel)/target relative to workspace root, refusing root escapes.
fn normalize_staged_rel_path(src_rel: &str, target: &str) -> Option<String> {
    if target.is_empty() || target.starts_with('/') || target.contains('\\') {
        return None;
    }
    let base_dir = src_rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    let combined = if base_dir.is_empty() {
        target.to_string()
    } else {
        format!("{base_dir}/{target}")
    };
    let mut stack: Vec<&str> = Vec::new();
    for part in combined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return None;
    }
    Some(stack.join("/"))
}

// #9627: lexical Rust scanner extracting real compile-time include_str!/include_bytes!/include!
// #9627: and #[path = "..."] string literals while ignoring comments, char literals, and string literals.
fn extract_rust_compile_time_refs(source: &str) -> Vec<(&'static str, usize, String)> {
    #[derive(Debug)]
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
            // #9627: skip escaped or single-char literals without swallowing Rust lifetimes.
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
                    Some(Tok::Str(path)),
                ) = (
                    tokens.get(idx + 1),
                    tokens.get(idx + 2),
                    tokens.get(idx + 3),
                ) {
                    let close = match open {
                        b'(' => b')',
                        b'[' => b']',
                        _ => b'}',
                    };
                    let closed = matches!(tokens.get(idx + 4), Some(Tok::Punct(c, _)) if *c == close)
                        || (matches!(tokens.get(idx + 4), Some(Tok::Punct(b',', _)))
                            && matches!(tokens.get(idx + 5), Some(Tok::Punct(c, _)) if *c == close));
                    if closed {
                        refs.push((kind, *tok_line, path.clone()));
                    }
                }
            }
            Tok::Punct(b'#', tok_line) => {
                if let (
                    Some(Tok::Punct(b'[', _)),
                    Some(Tok::Ident(attr, _)),
                    Some(Tok::Punct(b'=', _)),
                    Some(Tok::Str(path)),
                    Some(Tok::Punct(b']', _)),
                ) = (
                    tokens.get(idx + 1),
                    tokens.get(idx + 2),
                    tokens.get(idx + 3),
                    tokens.get(idx + 4),
                    tokens.get(idx + 5),
                ) && attr == "path"
                {
                    refs.push(("#[path]", *tok_line, path.clone()));
                }
            }
            _ => {}
        }
        idx += 1;
    }
    refs
}

#[test]
fn protocol_rsi_seed_two_crate_extraction_is_self_contained() {
    // #9627: stage ONLY crates/rsi-scoped-receipt and crates/rsi-common into an isolated tempdir
    // #9627: and confirm every compile-time include_str!/include_bytes!/include!/#[path] resolves inside the 2-crate tree.
    let src_root = workspace_root();
    let stage = tempfile::tempdir().expect("create 2-crate staging tempdir");
    for krate in ["crates/rsi-scoped-receipt", "crates/rsi-common"] {
        stage_clean_crate(&src_root, stage.path(), krate);
    }

    let mut staged_paths = Vec::new();
    let mut staged_symlinks = Vec::new();
    walk_relative_paths(
        stage.path(),
        stage.path(),
        &mut staged_paths,
        &mut staged_symlinks,
    );
    assert!(
        staged_symlinks.is_empty(),
        "2-crate staging tree must contain zero symlinks: {staged_symlinks:?}"
    );

    let rs_files: Vec<String> = staged_paths
        .iter()
        .filter(|path| path.ends_with(".rs"))
        .cloned()
        .collect();
    assert!(
        rs_files.len() > 200,
        "expected >200 Rust files in 2-crate staging tree, found {}",
        rs_files.len()
    );

    let mut include_str_count = 0usize;
    let mut path_attr_count = 0usize;
    let mut resolved_targets = BTreeSet::new();
    for rs_rel in &rs_files {
        let text = std::fs::read_to_string(stage.path().join(rs_rel))
            .unwrap_or_else(|err| panic!("read staged {rs_rel}: {err}"));
        for (kind, line_no, raw_target) in extract_rust_compile_time_refs(&text) {
            let norm = normalize_staged_rel_path(rs_rel, &raw_target).unwrap_or_else(|| {
                panic!(
                    "compile-time {kind} in {rs_rel}:{line_no} escapes 2-crate staging root: {raw_target}"
                )
            });
            assert!(
                norm.starts_with("crates/rsi-scoped-receipt/")
                    || norm.starts_with("crates/rsi-common/"),
                "compile-time {kind} in {rs_rel}:{line_no} points outside protocol-rsi-seed 2-crate closure: {norm}"
            );
            let target_path = stage.path().join(&norm);
            let meta = std::fs::symlink_metadata(&target_path).unwrap_or_else(|err| {
                panic!(
                    "compile-time {kind} in {rs_rel}:{line_no} missing in 2-crate staging tree ({norm}): {err}"
                )
            });
            assert!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "compile-time {kind} in {rs_rel}:{line_no} is not a regular non-symlink file: {norm}"
            );
            if kind == "include_str!" {
                include_str_count += 1;
            } else if kind == "#[path]" {
                path_attr_count += 1;
            }
            resolved_targets.insert(norm);
        }
    }

    assert!(
        include_str_count >= 10,
        "expected >=10 include_str! refs across protocol-rsi-seed crates, found {include_str_count}"
    );
    assert!(
        path_attr_count >= 15,
        "expected >=15 #[path] refs across protocol-rsi-seed crates, found {path_attr_count}"
    );
    for expected in [
        "crates/rsi-common/fixtures/canvas/graph3d-grouped.json",
        "crates/rsi-common/fixtures/canvas/graph3d-concept.json",
        "crates/rsi-common/fixtures/canvas/how-seed-fits-together.json",
        "crates/rsi-common/fixtures/fake-systemd-run.sh",
        "crates/rsi-scoped-receipt/tests/golden/receipts.jsonl",
        "crates/rsi-common/src/identity/old_harness.rs",
    ] {
        assert!(
            resolved_targets.contains(expected),
            "expected resolved 2-crate target missing: {expected}"
        );
    }

    // #9627: confirm the staged 2-crate tree also passes standalone hygiene scan with zero findings.
    let findings = scan_standalone_tree(stage.path(), &StandaloneOptions::for_seed_source_tree())
        .expect("standalone scan on staged 2-crate tree");
    assert_eq!(
        findings,
        Vec::new(),
        "staged 2-crate protocol-rsi-seed tree had hygiene findings: {findings:?}"
    );
}

#[test]
fn e2e_prebuild_bins_fixture_matches_legacy_script_list_when_present() {
    // #9627: keep crates/rsi/tests/fixtures/e2e-prebuild-bins.txt in lockstep with scripts/e2e-prebuild-bins.txt whenever present.
    let root = workspace_root();
    let legacy_path = root.join("scripts/e2e-prebuild-bins.txt");
    if !legacy_path.exists() {
        return;
    }
    let fixture_path = root.join("crates/rsi/tests/fixtures/e2e-prebuild-bins.txt");
    let active_lines = |path: &Path| -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect()
    };
    let legacy = active_lines(&legacy_path);
    let fixture = active_lines(&fixture_path);
    assert!(!legacy.is_empty(), "legacy e2e-prebuild-bins.txt is empty");
    assert_eq!(
        fixture, legacy,
        "crates/rsi/tests/fixtures/e2e-prebuild-bins.txt drifted from scripts/e2e-prebuild-bins.txt"
    );
}

#[test]
fn regression_multibyte_utf8_rust_source_passes_check_only_in_a_utf8_locale_1648() {
    // #1648: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    // #1648: plant multibyte UTF-8 characters in comments, string literals, char literals, and alongside include_str!.
    let rust_src = concat!(
        "// multibyte comment \u{2014} em dash\n",
        "pub const LABEL: &str = \"hello \u{2014} world\";\n",
        "pub const MARK: char = '\u{2014}';\n",
        "pub const DATA: &str = include_str!(\"data.txt\"); // trailing \u{2014} note\n",
    );
    let src = init_synthetic_seed_repo(
        &[],
        "",
        &[
            ("crates/seed-bins/src/lib.rs", rust_src),
            ("crates/seed-bins/src/data.txt", "hello\n"),
        ],
    );
    let out_parent = tempfile::tempdir().expect("create multibyte check-only tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");

    let output = Command::new(&script)
        .args([
            "--repo",
            src.path().to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
        ])
        .env("LC_ALL", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .output()
        .expect("run rehearse-export.sh --check-only in UTF-8 locale");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "rehearse-export.sh --check-only failed in UTF-8 locale:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("rehearse-export: clean") || stderr.contains("rehearse-export: clean"),
        "expected `rehearse-export: clean` in output:\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn regression_has_personal_path_prefix_gap_and_placeholders_1650() {
    // #1650: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let out_parent = tempfile::tempdir().expect("create personal-path prefix tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");

    // #1650: verify /Users/<handle> and /home/<handle> are refused regardless of preceding character.
    let refused_cases: [(&str, String); 10] = [
        (
            "key_eq_users",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("key=/", "Users", "/alice/x")
            ),
        ),
        (
            "quoted_users",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("/", "Users", "/alice")
            ),
        ),
        (
            "alnum_prefix_users",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("abc/", "Users", "/alice/x")
            ),
        ),
        (
            "colon_prefix_users",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("foo:/", "Users", "/alice/x")
            ),
        ),
        (
            "at_prefix_users",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("p@/", "Users", "/alice/x")
            ),
        ),
        (
            "key_eq_home",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("key=/", "home", "/alice/x")
            ),
        ),
        (
            "quoted_home",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("/", "home", "/alice")
            ),
        ),
        (
            "alnum_prefix_home",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("abc/", "home", "/alice/x")
            ),
        ),
        (
            "demo_home_real_user",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("$DEMO/", "home", "/alice/x")
            ),
        ),
        (
            "non_demo_home_grown",
            format!(
                "pub const V: &str = \"{}\";\n",
                concat!("abc/", "home", "/grown/x")
            ),
        ),
    ];
    for (label, rust_body) in refused_cases {
        let src = init_synthetic_seed_repo(&[], "", &[("crates/seed-bins/src/lib.rs", &rust_body)]);
        let res = run_cmd(
            script.to_str().expect("utf8 script"),
            &[
                "--repo",
                src.path().to_str().expect("utf8 src"),
                "--allowlist",
                allow_file.to_str().expect("utf8 allow"),
                "--check-only",
            ],
            None,
        );
        assert!(
            !res.status.success(),
            "rehearse-export.sh must refuse `{label}`"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains("personal path"),
            "expected `personal path` diagnostic for `{label}`, got: {stderr}"
        );
        assert!(
            !stderr.contains("alice") && !stderr.contains("grown"),
            "diagnostic must not leak handle for `{label}`: {stderr}"
        );
    }

    // #1650: verify placeholder users and documented $DEMO/home/<seed-state> paths remain allowed.
    let allowed_body = format!(
        "pub const P1: &str = \"{}\";\n\
         pub const P2: &str = \"{}\";\n\
         pub const P3: &str = \"{}\";\n\
         pub const P4: &str = \"{}\";\n\
         pub const P5: &str = \"{}\";\n\
         pub const D1: &str = \"{}\";\n\
         pub const D2: &str = \"{}\";\n\
         pub const D3: &str = \"{}\";\n",
        concat!("/", "Users", "/op/x"),
        concat!("key=/", "Users", "/op/x"),
        concat!("abc/", "Users", "/op/x"),
        concat!("/", "Users", "/user/x"),
        concat!("/", "home", "/user/x"),
        concat!("$DEMO/", "home", "/grown/policy"),
        concat!("$DEMO/", "home", "/daemon.sock"),
        concat!("$DEMO/", "home", "/seed.db"),
    );
    let allowed_src =
        init_synthetic_seed_repo(&[], "", &[("crates/seed-bins/src/lib.rs", &allowed_body)]);
    let ok = run_cmd(
        script.to_str().expect("utf8 script"),
        &[
            "--repo",
            allowed_src.path().to_str().expect("utf8 allowed src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
        ],
        None,
    );
    assert!(
        ok.status.success(),
        "placeholders and $DEMO/home paths must remain allowed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ok.stdout).contains("rehearse-export: clean ("),
        "expected clean output for allowed placeholders, got: {}",
        String::from_utf8_lossy(&ok.stdout)
    );
}

// #1653: write a PATH fake-cargo shim that serves offline metadata for all 5 Seed binaries and logs check/test runs without invoking real cargo.
#[cfg(unix)]
fn write_fake_cargo_shim_1653(shim_dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(shim_dir).expect("mkdir cargo shim bin");
    let cargo_shim = shim_dir.join("cargo");
    script::write(
        &cargo_shim,
        "#!/bin/sh\n\
         set -eu\n\
         if [ -n \"${SHIM_ANY_CALL_LOG:-}\" ]; then\n\
             printf '%s\\n' \"$*\" >> \"$SHIM_ANY_CALL_LOG\"\n\
         fi\n\
         manifest=\"\"\n\
         prev=\"\"\n\
         for a in \"$@\"; do\n\
             if [ \"$prev\" = \"--manifest-path\" ]; then\n\
                 manifest=\"$a\"\n\
                 break\n\
             fi\n\
             prev=\"$a\"\n\
         done\n\
         manifest_exists=\"no\"\n\
         if [ -n \"$manifest\" ] && [ -f \"$manifest\" ]; then\n\
             manifest_exists=\"yes\"\n\
         fi\n\
         if [ \"$1\" = \"metadata\" ]; then\n\
             cwd_phys=$(pwd -P)\n\
             if [ -n \"${SHIM_META_LOG:-}\" ]; then\n\
                 {\n\
                     printf 'ARGS=%s\\n' \"$*\"\n\
                     printf 'CWD_PHYS=%s\\n' \"$cwd_phys\"\n\
                     printf 'MANIFEST_PATH=%s\\n' \"$manifest\"\n\
                     printf 'MANIFEST_EXISTS=%s\\n' \"$manifest_exists\"\n\
                 } > \"$SHIM_META_LOG\"\n\
             fi\n\
             if [ \"$manifest_exists\" != \"yes\" ]; then\n\
                 printf 'cargo metadata manifest missing relative to %s: %s\\n' \"$cwd_phys\" \"$manifest\" >&2\n\
                 exit 98\n\
             fi\n\
             printf '{\"packages\":[{\"targets\":[{\"kind\":[\"bin\"],\"name\":\"seed\"},{\"kind\":[\"bin\"],\"name\":\"seedd\"},{\"kind\":[\"bin\"],\"name\":\"seed-agent-mcp\"},{\"kind\":[\"bin\"],\"name\":\"seed-rpc\"},{\"kind\":[\"bin\"],\"name\":\"seed-turn-shim\"}]}]}\\n'\n\
             exit 0\n\
         fi\n\
         if [ \"$1\" = \"check\" ] || [ \"$1\" = \"test\" ]; then\n\
             subcmd=\"$1\"\n\
             cwd_phys=$(pwd -P)\n\
             if [ \"$manifest_exists\" != \"yes\" ]; then\n\
                 printf 'cargo %s manifest missing relative to %s: %s\\n' \"$subcmd\" \"$cwd_phys\" \"$manifest\" >&2\n\
                 exit 98\n\
             fi\n\
             ws_dir=$(dirname \"$manifest\")\n\
             ws_phys=$(cd \"$ws_dir\" && pwd -P)\n\
             tgt_phys=$(cd \"${CARGO_TARGET_DIR:-}\" && pwd -P)\n\
             ws_owner=$(cat \"$ws_dir/.git/.rehearse-export-owner\" 2>/dev/null || printf 'MISSING')\n\
             tgt_owner=$(cat \"${CARGO_TARGET_DIR:-}/.rehearse-export-owner\" 2>/dev/null || printf 'MISSING')\n\
             cwd_has_cfg=\"no\"\n\
             [ -f .cargo/config.toml ] && cwd_has_cfg=\"yes\"\n\
             cwd_has_poison=\"no\"\n\
             grep -qE 'caller-poison-config|tmpdir-poison-config' .cargo/config.toml 2>/dev/null && cwd_has_poison=\"yes\"\n\
             ws_had_target_before=\"no\"\n\
             [ -e \"$ws_dir/target\" ] && ws_had_target_before=\"yes\"\n\
             ws_had_dirt_before=\"no\"\n\
             grep -q 'shim-staged-dirt' \"$ws_dir/Cargo.lock\" 2>/dev/null && ws_had_dirt_before=\"yes\"\n\
             has_git_pager=\"no\"\n\
             [ -n \"${GIT_PAGER+x}\" ] && has_git_pager=\"yes\"\n\
             has_pager=\"no\"\n\
             [ -n \"${PAGER+x}\" ] && has_pager=\"yes\"\n\
             if [ \"$subcmd\" = \"check\" ]; then\n\
                 log_dst=\"${SHIM_CHECK_LOG:-}\"\n\
             else\n\
                 log_dst=\"${SHIM_TEST_LOG:-}\"\n\
             fi\n\
             if [ -n \"$log_dst\" ]; then\n\
                 {\n\
                     printf 'ARGS=%s\\n' \"$*\"\n\
                     printf 'CWD_PHYS=%s\\n' \"$cwd_phys\"\n\
                     printf 'MANIFEST_PATH=%s\\n' \"$manifest\"\n\
                     printf 'MANIFEST_EXISTS=%s\\n' \"$manifest_exists\"\n\
                     printf 'WS_DIR=%s\\n' \"$ws_dir\"\n\
                     printf 'WS_PHYS=%s\\n' \"$ws_phys\"\n\
                     printf 'TARGET_DIR=%s\\n' \"${CARGO_TARGET_DIR:-}\"\n\
                     printf 'TARGET_PHYS=%s\\n' \"$tgt_phys\"\n\
                     printf 'WS_OWNER=%s\\n' \"$ws_owner\"\n\
                     printf 'TGT_OWNER=%s\\n' \"$tgt_owner\"\n\
                     printf 'CWD_HAS_CFG=%s\\n' \"$cwd_has_cfg\"\n\
                     printf 'CWD_HAS_POISON=%s\\n' \"$cwd_has_poison\"\n\
                     printf 'WS_HAD_TARGET_BEFORE=%s\\n' \"$ws_had_target_before\"\n\
                     printf 'WS_HAD_DIRT_BEFORE=%s\\n' \"$ws_had_dirt_before\"\n\
                     printf 'HAS_GIT_PAGER=%s\\n' \"$has_git_pager\"\n\
                     printf 'HAS_PAGER=%s\\n' \"$has_pager\"\n\
                 } > \"$log_dst\"\n\
             fi\n\
             printf '# shim-staged-dirt\\n' >> \"$ws_dir/Cargo.lock\"\n\
             mkdir -p \"$ws_dir/target\" \"${CARGO_TARGET_DIR:-}/debug\"\n\
             printf 'dirt\\n' > \"${CARGO_TARGET_DIR:-}/debug/marker\"\n\
             exit \"${SHIM_CARGO_EXIT:-0}\"\n\
         fi\n\
         printf 'unexpected cargo subcommand: %s\\n' \"$*\" >&2\n\
         exit 99\n",
    )
    .expect("write fake cargo shim");
    std::fs::set_permissions(&cargo_shim, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake cargo shim");
    cargo_shim
}

#[test]
fn cli_help_lists_verify_cargo_test_1653() {
    // #1653: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script");

    #[cfg(unix)]
    {
        let tmp = tempfile::tempdir().expect("create help shim tempdir");
        let shim_dir = tmp.path().join("cargo-shim-bin");
        write_fake_cargo_shim_1653(&shim_dir);
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        for flag in ["--help", "-h"] {
            let any_log = tmp
                .path()
                .join(format!("help-any-{}.log", flag.trim_start_matches('-')));
            let res = Command::new(script_str)
                .arg(flag)
                .current_dir(tmp.path())
                .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
                .env("SHIM_ANY_CALL_LOG", &any_log)
                .env("LC_ALL", "en_US.UTF-8")
                .env("LANG", "en_US.UTF-8")
                .env("LC_CTYPE", "en_US.UTF-8")
                .output()
                .expect("run rehearse-export.sh --help behind cargo shim");
            assert!(
                res.status.success(),
                "rehearse-export.sh {flag} failed:\n{}",
                String::from_utf8_lossy(&res.stderr)
            );
            let stdout = String::from_utf8_lossy(&res.stdout);
            assert!(
                stdout.contains("--verify-cargo-test"),
                "rehearse-export.sh {flag} must document --verify-cargo-test:\n{stdout}"
            );
            assert!(
                stdout.contains("--verify-cargo-check"),
                "rehearse-export.sh {flag} must document --verify-cargo-check:\n{stdout}"
            );
            assert!(
                !any_log.exists(),
                "rehearse-export.sh {flag} must never invoke cargo"
            );
        }
    }

    #[cfg(not(unix))]
    {
        let res = run_cmd(script_str, &["--help"], Some(&workspace_root()));
        assert!(res.status.success());
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(stdout.contains("--verify-cargo-test"), "{stdout}");
    }
}

#[test]
fn cli_duplicate_and_invalid_flags_refused_without_cargo_1653() {
    // #1653: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script");

    let bad_cli_cases: [(&str, &[&str], &str); 16] = [
        (
            "duplicate_check_only",
            &["--check-only", "--check-only"],
            "--check-only specified more than once",
        ),
        (
            "duplicate_verify_cargo_check",
            &["--verify-cargo-check", "--verify-cargo-check"],
            "--verify-cargo-check specified more than once",
        ),
        (
            "duplicate_verify_cargo_test",
            &["--verify-cargo-test", "--verify-cargo-test"],
            "--verify-cargo-test specified more than once",
        ),
        (
            "duplicate_allowlist",
            &["--allowlist", "a", "--allowlist", "b"],
            "--allowlist specified more than once",
        ),
        (
            "duplicate_allowlist_eq",
            &["--allowlist", "a", "--allowlist=b"],
            "--allowlist specified more than once",
        ),
        (
            "duplicate_out",
            &["--out", "a", "--out", "b"],
            "--out specified more than once",
        ),
        (
            "duplicate_out_eq",
            &["--out", "a", "--out=b"],
            "--out specified more than once",
        ),
        (
            "duplicate_repo",
            &["--repo", "a", "--repo", "b"],
            "--repo specified more than once",
        ),
        (
            "duplicate_repo_eq",
            &["--repo", "a", "--repo=b"],
            "--repo specified more than once",
        ),
        (
            "verify_cargo_test_value_form",
            &["--verify-cargo-test=yes"],
            "unknown option",
        ),
        (
            "verify_cargo_check_value_form",
            &["--verify-cargo-check=yes"],
            "unknown option",
        ),
        (
            "check_only_value_form",
            &["--check-only=yes"],
            "unknown option",
        ),
        (
            "empty_out_arg",
            &["--out", ""],
            "--out requires a non-empty directory argument",
        ),
        (
            "empty_repo_arg",
            &["--repo", ""],
            "--repo requires a non-empty directory argument",
        ),
        (
            "empty_allowlist_arg",
            &["--allowlist", ""],
            "--allowlist requires a non-empty file argument",
        ),
        (
            "missing_mode_mentions_verify_cargo_test",
            &[],
            "--verify-cargo-test",
        ),
    ];

    #[cfg(unix)]
    {
        let tmp = tempfile::tempdir().expect("create duplicate-flag shim tempdir");
        let shim_dir = tmp.path().join("cargo-shim-bin");
        write_fake_cargo_shim_1653(&shim_dir);
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

        // #1653: run every negative CLI case behind the fake-cargo shim and assert cargo is never invoked.
        for (label, args, expected_err) in bad_cli_cases {
            let neg_any_log = tmp.path().join(format!("neg-any-{label}.log"));
            let res = Command::new(script_str)
                .args(args)
                .current_dir(tmp.path())
                .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
                .env("SHIM_ANY_CALL_LOG", &neg_any_log)
                .env("SHIM_CARGO_EXIT", "0")
                .env("LC_ALL", "en_US.UTF-8")
                .env("LANG", "en_US.UTF-8")
                .env("LC_CTYPE", "en_US.UTF-8")
                .output()
                .expect("run negative CLI case behind cargo shim");
            assert!(
                !res.status.success(),
                "CLI negative case `{label}` must fail closed"
            );
            let stderr = String::from_utf8_lossy(&res.stderr);
            assert!(
                stderr.contains(expected_err),
                "expected `{expected_err}` for `{label}`, got: {stderr}"
            );
            assert!(
                !neg_any_log.exists(),
                "negative CLI case `{label}` must never invoke cargo"
            );
        }
    }

    #[cfg(not(unix))]
    for (label, args, expected_err) in bad_cli_cases {
        let res = run_cmd(script_str, args, Some(&workspace_root()));
        assert!(
            !res.status.success(),
            "CLI negative case `{label}` must fail closed"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains(expected_err),
            "expected `{expected_err}` for `{label}`, got: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn verify_cargo_check_and_test_run_in_staged_cwd_and_keep_out_clean_1653() {
    use std::os::unix::fs::PermissionsExt;

    // #1653: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script");
    let tmp = tempfile::tempdir().expect("create verify-cargo-test wiring tempdir");
    let tmp_root = std::fs::canonicalize(tmp.path()).expect("canonicalize tmp_root");
    let repo_root_phys = std::fs::canonicalize(workspace_root()).expect("canonicalize repo_root");
    let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

    // #1653: create a caller tree with a poisoned .cargo/config.toml to prove cargo never runs in caller cwd.
    let caller_root = tmp_root.join("caller-tree");
    let caller_cwd = caller_root.join("nested/work");
    std::fs::create_dir_all(caller_root.join(".cargo")).expect("mkdir caller .cargo");
    std::fs::create_dir_all(&caller_cwd).expect("mkdir caller_cwd");
    std::fs::write(
        caller_root.join(".cargo/config.toml"),
        "# caller-poison-config\n[build]\nrustflags = [\"--caller-leak\"]\n",
    )
    .expect("write poisoned caller .cargo/config.toml");

    // #1653: synthetic Seed repo carrying its own .cargo/config.toml so staged cwd sees exported config only.
    let src = init_synthetic_seed_repo(&[], "", &[(".cargo/config.toml", "[build]\n")]);
    let src_phys = std::fs::canonicalize(src.path()).expect("canonicalize src");
    let allow_file = tmp_root.join("allowlist.txt");
    std::fs::write(
        &allow_file,
        format!(".cargo/config.toml\n{SYNTHETIC_ALLOWLIST}"),
    )
    .expect("write allowlist");

    let shim_dir = tmp_root.join("cargo-shim-bin");
    write_fake_cargo_shim_1653(&shim_dir);

    let run_with_cargo_shim =
        |args: &[&str], check_log: &Path, test_log: &Path, exit_code: &str| {
            Command::new(script_str)
                .args(args)
                .current_dir(&caller_cwd)
                .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
                .env("SHIM_CHECK_LOG", check_log)
                .env("SHIM_TEST_LOG", test_log)
                .env("SHIM_CARGO_EXIT", exit_code)
                .env("GIT_PAGER", "poison-pager")
                .env("PAGER", "poison-pager")
                .env("LC_ALL", "en_US.UTF-8")
                .env("LANG", "en_US.UTF-8")
                .env("LC_CTYPE", "en_US.UTF-8")
                .output()
                .expect("run rehearse-export.sh with cargo shim")
        };

    let assert_shim_log = |log_file: &Path, expected_subcmd: &str, forbidden_out: Option<&Path>| {
        let log = std::fs::read_to_string(log_file)
            .unwrap_or_else(|err| panic!("read cargo shim log {}: {err}", log_file.display()));
        let mut args_line = String::new();
        let mut cwd_phys = String::new();
        let mut manifest_exists = String::new();
        let mut ws_dir = String::new();
        let mut ws_phys = String::new();
        let mut target_dir = String::new();
        let mut target_phys = String::new();
        let mut ws_owner = String::new();
        let mut tgt_owner = String::new();
        let mut cwd_has_cfg = String::new();
        let mut cwd_has_poison = String::new();
        let mut ws_had_target_before = String::new();
        let mut ws_had_dirt_before = String::new();
        let mut has_git_pager = String::new();
        let mut has_pager = String::new();
        for line in log.lines() {
            if let Some(v) = line.strip_prefix("ARGS=") {
                args_line = v.to_string();
            } else if let Some(v) = line.strip_prefix("CWD_PHYS=") {
                cwd_phys = v.to_string();
            } else if let Some(v) = line.strip_prefix("MANIFEST_EXISTS=") {
                manifest_exists = v.to_string();
            } else if let Some(v) = line.strip_prefix("WS_DIR=") {
                ws_dir = v.to_string();
            } else if let Some(v) = line.strip_prefix("WS_PHYS=") {
                ws_phys = v.to_string();
            } else if let Some(v) = line.strip_prefix("TARGET_DIR=") {
                target_dir = v.to_string();
            } else if let Some(v) = line.strip_prefix("TARGET_PHYS=") {
                target_phys = v.to_string();
            } else if let Some(v) = line.strip_prefix("WS_OWNER=") {
                ws_owner = v.to_string();
            } else if let Some(v) = line.strip_prefix("TGT_OWNER=") {
                tgt_owner = v.to_string();
            } else if let Some(v) = line.strip_prefix("CWD_HAS_CFG=") {
                cwd_has_cfg = v.to_string();
            } else if let Some(v) = line.strip_prefix("CWD_HAS_POISON=") {
                cwd_has_poison = v.to_string();
            } else if let Some(v) = line.strip_prefix("WS_HAD_TARGET_BEFORE=") {
                ws_had_target_before = v.to_string();
            } else if let Some(v) = line.strip_prefix("WS_HAD_DIRT_BEFORE=") {
                ws_had_dirt_before = v.to_string();
            } else if let Some(v) = line.strip_prefix("HAS_GIT_PAGER=") {
                has_git_pager = v.to_string();
            } else if let Some(v) = line.strip_prefix("HAS_PAGER=") {
                has_pager = v.to_string();
            }
        }
        let (expected_prefix, expected_ws_leaf, expected_tgt_leaf) = match expected_subcmd {
            "test" => (
                "test --workspace --lib --offline --locked",
                "cargo-test-ws",
                "cargo-test-target",
            ),
            "check" => (
                "check --workspace --all-targets --offline --locked",
                "cargo-check-ws",
                "cargo-check-target",
            ),
            other => panic!("unexpected subcmd {other}"),
        };
        assert!(
            args_line.contains(expected_prefix),
            "cargo {expected_subcmd} argv must contain `{expected_prefix}`:\n{log}"
        );
        assert_eq!(
            args_line,
            format!("{expected_prefix} --manifest-path ./Cargo.toml"),
            "unexpected cargo {expected_subcmd} argv:\n{log}"
        );
        assert_eq!(
            manifest_exists, "yes",
            "cargo {expected_subcmd} --manifest-path must exist relative to cwd:\n{log}"
        );
        assert_eq!(
            cwd_phys, ws_phys,
            "cargo {expected_subcmd} must run with cwd equal to the staged copy physical path:\n{log}"
        );
        let sys_tmp_phys = std::fs::canonicalize("/tmp").expect("canonicalize /tmp");
        assert!(
            Path::new(&cwd_phys).starts_with(&sys_tmp_phys),
            "staged workspace must live under physical /tmp ({}): {cwd_phys}",
            sys_tmp_phys.display()
        );
        assert!(
            ws_phys.ends_with(&format!("/{expected_ws_leaf}")),
            "cargo {expected_subcmd} must run in disposable {expected_ws_leaf}: {ws_phys}"
        );
        assert!(
            target_phys.ends_with(&format!("/{expected_tgt_leaf}")),
            "CARGO_TARGET_DIR must point to disposable {expected_tgt_leaf}: {target_phys}"
        );
        assert_eq!(
            Path::new(&cwd_phys).parent(),
            Path::new(&target_phys).parent(),
            "staged workspace and target dir must share tmp_root:\n{log}"
        );
        assert!(
            Path::new(&cwd_phys)
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rehearse-export.")),
            "staged workspace must live under rehearse-export tmp_root: {cwd_phys}"
        );
        let cwd_path = Path::new(&cwd_phys);
        assert!(
            !cwd_path.starts_with(&caller_root),
            "cargo cwd must not live under caller tree with poisoned .cargo/config.toml:\n{log}"
        );
        assert!(
            !cwd_path.starts_with(&repo_root_phys) && !cwd_path.starts_with(&src_phys),
            "cargo cwd must not live under source repo root:\n{log}"
        );
        assert_eq!(
            cwd_has_cfg, "yes",
            "staged cargo cwd must contain exported .cargo/config.toml:\n{log}"
        );
        assert_eq!(
            cwd_has_poison, "no",
            "staged cargo cwd must not see caller's poisoned .cargo/config.toml:\n{log}"
        );
        assert_eq!(
            ws_had_target_before, "no",
            "staged copy must start free of target/ (proving stage_dir stayed clean):\n{log}"
        );
        assert_eq!(
            ws_had_dirt_before, "no",
            "staged copy must start with untouched Cargo.lock (proving stage_dir stayed clean):\n{log}"
        );
        assert_eq!(has_git_pager, "no", "GIT_PAGER must be unset:\n{log}");
        assert_eq!(has_pager, "no", "PAGER must be unset:\n{log}");
        assert!(
            ws_owner.starts_with("rehearse-export:") && ws_owner == tgt_owner,
            "staged workspace and target dir must share this run's ownership marker:\n{log}"
        );
        if let Some(out_dir) = forbidden_out {
            let out_str = out_dir.to_str().expect("utf8 out_dir");
            assert!(
                !cwd_path.starts_with(out_dir)
                    && !Path::new(&target_phys).starts_with(out_dir)
                    && !ws_dir.starts_with(out_str)
                    && !target_dir.starts_with(out_str),
                "staged cargo dirs must live outside --out ({out_str}):\n{log}"
            );
        }
    };

    // #1653: 1) --out with both --verify-cargo-check and --verify-cargo-test runs in staged copies and keeps --out clean.
    let full_out = tmp_root.join("full-out");
    let full_check_log = tmp_root.join("full-check.log");
    let full_test_log = tmp_root.join("full-test.log");
    let full_res = run_with_cargo_shim(
        &[
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            full_out.to_str().expect("utf8 full_out"),
            "--verify-cargo-check",
            "--verify-cargo-test",
        ],
        &full_check_log,
        &full_test_log,
        "0",
    );
    assert!(
        full_res.status.success(),
        "--out --verify-cargo-check --verify-cargo-test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&full_res.stdout),
        String::from_utf8_lossy(&full_res.stderr)
    );
    let clean_line = String::from_utf8_lossy(&full_res.stdout).trim().to_string();
    assert!(
        clean_line.starts_with("rehearse-export: clean ("),
        "unexpected clean line: {clean_line}"
    );
    assert_shim_log(&full_check_log, "check", Some(&full_out));
    assert_shim_log(&full_test_log, "test", Some(&full_out));
    assert!(
        !full_out.join("target").exists(),
        "--out must not gain target/ after cargo verification"
    );
    assert!(
        !std::fs::read_to_string(full_out.join("Cargo.lock"))
            .expect("read exported Cargo.lock")
            .contains("shim-staged-dirt"),
        "--out Cargo.lock must remain untouched"
    );
    assert!(
        !full_out.join(".rehearse-export-owner").exists()
            && !full_out.join(".git/.rehearse-export-owner").exists(),
        "--out must not retain ownership marker files"
    );
    assert!(
        git_stdout(&full_out, &["status", "--porcelain", "--ignored"]).is_empty(),
        "--out git status --porcelain --ignored must be empty"
    );

    // #1653: 2) standalone --verify-cargo-test without --out or --check-only runs in staged copy and prints clean line.
    let solo_check_log = tmp_root.join("solo-check.log");
    let solo_test_log = tmp_root.join("solo-test.log");
    let solo_res = run_with_cargo_shim(
        &[
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--verify-cargo-test",
        ],
        &solo_check_log,
        &solo_test_log,
        "0",
    );
    assert!(
        solo_res.status.success(),
        "standalone --verify-cargo-test failed:\n{}",
        String::from_utf8_lossy(&solo_res.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&solo_res.stdout).trim(), clean_line);
    assert!(
        !solo_check_log.exists(),
        "cargo check must not run without --verify-cargo-check"
    );
    assert_shim_log(&solo_test_log, "test", None);

    // #1653: 3) in-place --check-only --out with --verify-cargo-check --verify-cargo-test keeps --out clean.
    let inplace_check_log = tmp_root.join("inplace-check.log");
    let inplace_test_log = tmp_root.join("inplace-test.log");
    let inplace_res = run_with_cargo_shim(
        &[
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--out",
            full_out.to_str().expect("utf8 full_out"),
            "--verify-cargo-check",
            "--verify-cargo-test",
        ],
        &inplace_check_log,
        &inplace_test_log,
        "0",
    );
    assert!(
        inplace_res.status.success(),
        "in-place --check-only --out --verify-cargo-check --verify-cargo-test failed:\n{}",
        String::from_utf8_lossy(&inplace_res.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&inplace_res.stdout).trim(),
        clean_line
    );
    assert_shim_log(&inplace_check_log, "check", Some(&full_out));
    assert_shim_log(&inplace_test_log, "test", Some(&full_out));
    assert!(!full_out.join("target").exists());
    assert!(
        !full_out.join(".rehearse-export-owner").exists()
            && !full_out.join(".git/.rehearse-export-owner").exists()
    );
    assert!(git_stdout(&full_out, &["status", "--porcelain", "--ignored"]).is_empty());

    // #1653: 4) failing cargo test exits non-zero, prints no clean line, and never publishes --out.
    let fail_out = tmp_root.join("fail-out");
    let fail_check_log = tmp_root.join("fail-check.log");
    let fail_test_log = tmp_root.join("fail-test.log");
    let fail_res = run_with_cargo_shim(
        &[
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            fail_out.to_str().expect("utf8 fail_out"),
            "--verify-cargo-test",
        ],
        &fail_check_log,
        &fail_test_log,
        "101",
    );
    assert!(
        !fail_res.status.success(),
        "failing cargo test must fail rehearse-export.sh non-zero"
    );
    assert!(
        String::from_utf8_lossy(&fail_res.stdout).trim().is_empty(),
        "failing --verify-cargo-test must not print a clean line"
    );
    let fail_stderr = String::from_utf8_lossy(&fail_res.stderr);
    assert!(
        fail_stderr.contains("cargo test --workspace --lib --offline --locked failed"),
        "expected cargo test failure diagnostic, got: {fail_stderr}"
    );
    assert!(
        !fail_out.exists(),
        "failing --verify-cargo-test must not publish --out"
    );
    assert_shim_log(&fail_test_log, "test", Some(&fail_out));

    // #1653: 5) forged ownership marker in cargo-test-ws refuses before invoking cargo test.
    let which_tar = run_cmd("which", &["tar"], None);
    assert!(which_tar.status.success(), "which tar failed");
    let real_tar = String::from_utf8_lossy(&which_tar.stdout)
        .trim()
        .to_string();
    let forged_tar_dir = tmp_root.join("shim-tar-cargo-test");
    std::fs::create_dir_all(&forged_tar_dir).expect("mkdir forged_tar_dir");
    let tar_shim = forged_tar_dir.join("tar");
    script::write(
        &tar_shim,
        format!(
            "#!/bin/sh\n\
             \"{real_tar}\" \"$@\" || exit $?\n\
             if [ \"$1\" = \"-xf\" ]; then\n\
                 case \"$PWD\" in\n\
                     */cargo-test-ws)\n\
                         printf 'rehearse-export:forged-cargo-test\\n' > \"$PWD/.git/.rehearse-export-owner\"\n\
                         ;;\n\
                 esac\n\
             fi\n"
        ),
    )
    .expect("write cargo-test tar shim");
    std::fs::set_permissions(&tar_shim, std::fs::Permissions::from_mode(0o755))
        .expect("chmod cargo-test tar shim");
    let forged_test_log = tmp_root.join("forged-test.log");
    let forged_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--verify-cargo-test",
        ])
        .current_dir(&caller_cwd)
        .env(
            "PATH",
            format!(
                "{}:{}:{orig_path}",
                forged_tar_dir.display(),
                shim_dir.display()
            ),
        )
        .env("SHIM_TEST_LOG", &forged_test_log)
        .env("SHIM_CARGO_EXIT", "0")
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run cargo-test ownership mismatch test");
    assert!(
        !forged_res.status.success(),
        "forged ownership marker in cargo-test-ws must refuse before running cargo test"
    );
    let forged_stderr = String::from_utf8_lossy(&forged_res.stderr);
    assert!(
        forged_stderr.contains("refusing to run cargo test: workspace ownership marker mismatch"),
        "expected cargo-test ownership mismatch diagnostic, got: {forged_stderr}"
    );
    assert!(
        !forged_test_log.exists(),
        "cargo test must never run after workspace ownership marker mismatch"
    );
}

#[test]
fn cli_missing_and_flag_like_values_refused_without_cargo_1653() {
    // #1653: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script");

    let cases: [(&str, &[&str], &str); 15] = [
        (
            "missing_out",
            &["--out"],
            "--out requires a directory argument",
        ),
        (
            "out_flag_like",
            &["--out", "--verify-cargo-test"],
            "--out value must not start with '-'",
        ),
        (
            "out_eq_flag_like",
            &["--out=--verify-cargo-test"],
            "--out value must not start with '-'",
        ),
        (
            "out_short_dash",
            &["--out", "-x"],
            "--out value must not start with '-'",
        ),
        (
            "out_eq_short_dash",
            &["--out=-x"],
            "--out value must not start with '-'",
        ),
        (
            "missing_repo",
            &["--repo"],
            "--repo requires a directory argument",
        ),
        (
            "repo_flag_like",
            &["--repo", "--check-only"],
            "--repo value must not start with '-'",
        ),
        (
            "repo_eq_flag_like",
            &["--repo=--check-only"],
            "--repo value must not start with '-'",
        ),
        (
            "repo_short_dash",
            &["--repo", "-r"],
            "--repo value must not start with '-'",
        ),
        (
            "repo_eq_short_dash",
            &["--repo=-r"],
            "--repo value must not start with '-'",
        ),
        (
            "missing_allowlist",
            &["--allowlist"],
            "--allowlist requires a file argument",
        ),
        (
            "allowlist_flag_like",
            &["--allowlist", "--check-only"],
            "--allowlist value must not start with '-'",
        ),
        (
            "allowlist_eq_flag_like",
            &["--allowlist=--check-only"],
            "--allowlist value must not start with '-'",
        ),
        (
            "allowlist_short_dash",
            &["--allowlist", "-f"],
            "--allowlist value must not start with '-'",
        ),
        (
            "allowlist_eq_short_dash",
            &["--allowlist=-f"],
            "--allowlist value must not start with '-'",
        ),
    ];

    #[cfg(unix)]
    {
        let sys_tmp = std::fs::canonicalize("/tmp").expect("canonicalize /tmp");
        let tmp = tempfile::Builder::new()
            .prefix("rehearse-flag-1653-")
            .tempdir_in(&sys_tmp)
            .expect("create flag-like CLI tempdir under physical /tmp");
        let shim_dir = tmp.path().join("cargo-shim-bin");
        write_fake_cargo_shim_1653(&shim_dir);
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

        for (label, args, expected_err) in cases {
            let any_log = tmp.path().join(format!("flag-any-{label}.log"));
            let res = Command::new(script_str)
                .args(args)
                .current_dir(tmp.path())
                .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
                .env("SHIM_ANY_CALL_LOG", &any_log)
                .env("LC_ALL", "en_US.UTF-8")
                .env("LANG", "en_US.UTF-8")
                .env("LC_CTYPE", "en_US.UTF-8")
                .output()
                .expect("run flag-like value CLI case behind cargo shim");
            assert!(!res.status.success(), "CLI case `{label}` must fail closed");
            let stderr = String::from_utf8_lossy(&res.stderr);
            assert!(
                stderr.contains(expected_err),
                "expected `{expected_err}` for `{label}`, got: {stderr}"
            );
            assert!(
                !any_log.exists(),
                "CLI case `{label}` must never invoke cargo"
            );
        }
    }

    #[cfg(not(unix))]
    for (label, args, expected_err) in cases {
        let res = run_cmd(script_str, args, Some(&workspace_root()));
        assert!(!res.status.success(), "CLI case `{label}` must fail closed");
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains(expected_err),
            "expected `{expected_err}` for `{label}`, got: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn regression_symlinked_ancestors_and_raw_mktemp_symlink_refused_1653() {
    use std::os::unix::fs::PermissionsExt;

    // #1653: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script");
    let sys_tmp = std::fs::canonicalize("/tmp").expect("canonicalize /tmp");
    let tmp = tempfile::Builder::new()
        .prefix("rehearse-sym-1653-")
        .tempdir_in(&sys_tmp)
        .expect("create symlink-ancestor tempdir under physical /tmp");
    let root = std::fs::canonicalize(tmp.path()).expect("canonicalize root");
    let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

    let shim_dir = root.join("cargo-shim-bin");
    write_fake_cargo_shim_1653(&shim_dir);

    // #1653: build a clean synthetic Seed repo inside a real directory under physical /tmp.
    let src = init_synthetic_seed_repo(&[], "", &[]);
    let src_phys = std::fs::canonicalize(src.path()).expect("canonicalize src");
    let real_parent = root.join("real-parent");
    std::fs::create_dir_all(&real_parent).expect("mkdir real-parent");
    let allow_file = real_parent.join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");

    // #1653: symlinked ancestor pointing to the parent of src_phys and to real_parent.
    let repo_ancestor_link = root.join("repo-ancestor-link");
    std::os::unix::fs::symlink(
        src_phys.parent().expect("src_phys parent"),
        &repo_ancestor_link,
    )
    .expect("symlink repo ancestor");
    let repo_via_link = repo_ancestor_link.join(src_phys.file_name().expect("src_phys leaf"));

    let out_ancestor_link = root.join("out-ancestor-link");
    std::os::unix::fs::symlink(&real_parent, &out_ancestor_link).expect("symlink out ancestor");
    let out_via_link = out_ancestor_link.join("exported");
    let allow_via_link = out_ancestor_link.join("allowlist.txt");

    // #1653: 1) --repo through a symlinked ancestor must be refused without invoking cargo.
    let repo_any_log = root.join("repo-any.log");
    let repo_res = Command::new(script_str)
        .args([
            "--repo",
            repo_via_link.to_str().expect("utf8 repo_via_link"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
        ])
        .current_dir(&root)
        .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
        .env("SHIM_ANY_CALL_LOG", &repo_any_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run --repo symlinked ancestor test");
    assert!(
        !repo_res.status.success(),
        "--repo through a symlinked ancestor must be refused"
    );
    let repo_stderr = String::from_utf8_lossy(&repo_res.stderr);
    assert!(
        repo_stderr.contains("must not be or traverse a symlink"),
        "expected symlink ancestor diagnostic for --repo, got: {repo_stderr}"
    );
    assert!(
        !repo_any_log.exists(),
        "--repo symlinked ancestor refusal must never invoke cargo"
    );

    // #1653: 2) --out through a symlinked ancestor must be refused without creating output or invoking cargo.
    let out_any_log = root.join("out-any.log");
    let out_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            out_via_link.to_str().expect("utf8 out_via_link"),
        ])
        .current_dir(&root)
        .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
        .env("SHIM_ANY_CALL_LOG", &out_any_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run --out symlinked ancestor test");
    assert!(
        !out_res.status.success(),
        "--out through a symlinked ancestor must be refused"
    );
    let out_stderr = String::from_utf8_lossy(&out_res.stderr);
    assert!(
        out_stderr.contains("must not be or traverse a symlink"),
        "expected symlink ancestor diagnostic for --out, got: {out_stderr}"
    );
    assert!(
        !real_parent.join("exported").exists(),
        "refused --out through symlinked ancestor must not create target directory"
    );
    assert!(
        !out_any_log.exists(),
        "--out symlinked ancestor refusal must never invoke cargo"
    );

    // #1653: 3) --check-only --out through a symlinked ancestor must also be refused without invoking cargo.
    let check_any_log = root.join("check-out-any.log");
    let check_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--out",
            out_via_link.to_str().expect("utf8 out_via_link"),
        ])
        .current_dir(&root)
        .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
        .env("SHIM_ANY_CALL_LOG", &check_any_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run --check-only --out symlinked ancestor test");
    assert!(!check_res.status.success());
    assert!(
        String::from_utf8_lossy(&check_res.stderr).contains("must not be or traverse a symlink")
    );
    assert!(!check_any_log.exists());

    // #1653: 4) --allowlist through a symlinked ancestor must also be refused without invoking cargo.
    let allow_any_log = root.join("allow-any.log");
    let allow_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_via_link.to_str().expect("utf8 allow_via_link"),
            "--check-only",
        ])
        .current_dir(&root)
        .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
        .env("SHIM_ANY_CALL_LOG", &allow_any_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run --allowlist symlinked ancestor test");
    assert!(!allow_res.status.success());
    assert!(
        String::from_utf8_lossy(&allow_res.stderr).contains("must not be or traverse a symlink")
    );
    assert!(!allow_any_log.exists());

    // #1653: 5) raw mktemp -d returning a symlink to a foreign directory must fail closed without stamping or deleting it.
    let foreign_dir = root.join("foreign-victim");
    std::fs::create_dir_all(&foreign_dir).expect("mkdir foreign_dir");
    std::fs::write(foreign_dir.join("canary.txt"), "keep-me\n").expect("write foreign canary");
    let mktemp_symlink_path = root.join("mktemp-returned-symlink");
    let mktemp_shim_dir = root.join("mktemp-shim-bin");
    std::fs::create_dir_all(&mktemp_shim_dir).expect("mkdir mktemp shim dir");
    let mktemp_shim = mktemp_shim_dir.join("mktemp");
    script::write(
        &mktemp_shim,
        format!(
            "#!/bin/sh\n\
             set -eu\n\
             rm -f \"{}\"\n\
             ln -s \"{}\" \"{}\"\n\
             printf '%s\\n' \"{}\"\n",
            mktemp_symlink_path.display(),
            foreign_dir.display(),
            mktemp_symlink_path.display(),
            mktemp_symlink_path.display()
        ),
    )
    .expect("write mktemp symlink shim");
    std::fs::set_permissions(&mktemp_shim, std::fs::Permissions::from_mode(0o755))
        .expect("chmod mktemp symlink shim");
    let mktemp_any_log = root.join("mktemp-any.log");
    let mktemp_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
        ])
        .current_dir(&root)
        .env(
            "PATH",
            format!(
                "{}:{}:{orig_path}",
                mktemp_shim_dir.display(),
                shim_dir.display()
            ),
        )
        .env("SHIM_ANY_CALL_LOG", &mktemp_any_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run raw mktemp symlink refusal test");
    assert!(
        !mktemp_res.status.success(),
        "raw mktemp -d symlink must be refused"
    );
    let mktemp_stderr = String::from_utf8_lossy(&mktemp_res.stderr);
    assert!(
        mktemp_stderr.contains("failed to create non-symlink temporary directory"),
        "expected raw mktemp refusal diagnostic, got: {mktemp_stderr}"
    );
    assert!(
        foreign_dir.join("canary.txt").is_file(),
        "foreign directory target must remain untouched and not be deleted"
    );
    assert!(
        !foreign_dir.join(".rehearse-export-owner").exists(),
        "foreign directory target must never be stamped with an ownership marker"
    );
    assert!(
        !mktemp_any_log.exists(),
        "raw mktemp symlink refusal must never invoke cargo"
    );
}

#[cfg(unix)]
#[test]
fn regression_relative_check_only_out_resolves_manifest_once_1653() {
    // #1653: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script");
    let sys_tmp = std::fs::canonicalize("/tmp").expect("canonicalize /tmp");
    let tmp = tempfile::Builder::new()
        .prefix("rehearse-rel-1653-")
        .tempdir_in(&sys_tmp)
        .expect("create relative-out tempdir under physical /tmp");
    let root = std::fs::canonicalize(tmp.path()).expect("canonicalize root");
    let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

    let shim_dir = root.join("cargo-shim-bin");
    write_fake_cargo_shim_1653(&shim_dir);

    let src = init_synthetic_seed_repo(&[], "", &[(".cargo/config.toml", "[build]\n")]);
    let src_phys = std::fs::canonicalize(src.path()).expect("canonicalize src");
    let allow_file = root.join("allowlist.txt");
    std::fs::write(
        &allow_file,
        format!(".cargo/config.toml\n{SYNTHETIC_ALLOWLIST}"),
    )
    .expect("write allowlist");

    // #1653: export to a relative directory name `rel_export` from `root`.
    let export_meta_log = root.join("export-meta.log");
    let export_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            "rel_export",
        ])
        .current_dir(&root)
        .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
        .env("SHIM_META_LOG", &export_meta_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("export to relative rel_export");
    assert!(
        export_res.status.success(),
        "export to rel_export failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&export_res.stdout),
        String::from_utf8_lossy(&export_res.stderr)
    );
    let clean_line = String::from_utf8_lossy(&export_res.stdout)
        .trim()
        .to_string();

    // #1653: run `--check-only --out rel_export` (and with cargo check/test) from `root` and verify manifest-path exists relative to shim pwd -P.
    let check_meta_log = root.join("check-meta.log");
    let check_cargo_log = root.join("check-cargo.log");
    let test_cargo_log = root.join("test-cargo.log");
    let check_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--out",
            "rel_export",
            "--verify-cargo-check",
            "--verify-cargo-test",
        ])
        .current_dir(&root)
        .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
        .env("SHIM_META_LOG", &check_meta_log)
        .env("SHIM_CHECK_LOG", &check_cargo_log)
        .env("SHIM_TEST_LOG", &test_cargo_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run --check-only --out rel_export behind cargo shim");
    assert!(
        check_res.status.success(),
        "--check-only --out rel_export failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check_res.stdout),
        String::from_utf8_lossy(&check_res.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&check_res.stdout).trim(),
        clean_line
    );

    let rel_export_phys =
        std::fs::canonicalize(root.join("rel_export")).expect("canonicalize rel_export");
    let meta_log = std::fs::read_to_string(&check_meta_log).expect("read metadata shim log");
    assert!(
        meta_log.contains("MANIFEST_PATH=./Cargo.toml\n"),
        "cargo metadata must receive ./Cargo.toml:\n{meta_log}"
    );
    assert!(
        meta_log.contains("MANIFEST_EXISTS=yes\n"),
        "cargo metadata manifest must exist relative to its pwd -P:\n{meta_log}"
    );
    assert!(
        meta_log.contains(&format!("CWD_PHYS={}\n", rel_export_phys.display())),
        "cargo metadata cwd must be canonical rel_export ({}):\n{meta_log}",
        rel_export_phys.display()
    );
    for log_path in [&check_cargo_log, &test_cargo_log] {
        let content = std::fs::read_to_string(log_path).expect("read cargo shim log");
        assert!(
            content.contains("MANIFEST_PATH=./Cargo.toml\n")
                && content.contains("MANIFEST_EXISTS=yes\n"),
            "staged cargo manifest must exist relative to its pwd -P:\n{content}"
        );
    }
    assert!(!rel_export_phys.join("target").exists());
    assert!(git_stdout(&rel_export_phys, &["status", "--porcelain", "--ignored"]).is_empty());
}

#[cfg(unix)]
#[test]
fn regression_poisoned_tmpdir_ignored_for_cargo_staging_1653() {
    // #1653: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script");
    let sys_tmp = std::fs::canonicalize("/tmp").expect("canonicalize /tmp");
    let tmp = tempfile::Builder::new()
        .prefix("rehearse-tmpdir-1653-")
        .tempdir_in(&sys_tmp)
        .expect("create poisoned-tmpdir test root under physical /tmp");
    let root = std::fs::canonicalize(tmp.path()).expect("canonicalize root");
    let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

    // #1653: place TMPDIR beneath a directory carrying a poisoned .cargo/config.toml.
    let poison_parent = root.join("poison-tmpdir-parent");
    let poison_tmpdir = poison_parent.join("tmp");
    std::fs::create_dir_all(poison_parent.join(".cargo")).expect("mkdir poison .cargo");
    std::fs::create_dir_all(&poison_tmpdir).expect("mkdir poison tmp");
    std::fs::write(
        poison_parent.join(".cargo/config.toml"),
        "# tmpdir-poison-config\n[build]\nrustflags = [\"--tmpdir-leak\"]\n",
    )
    .expect("write poisoned TMPDIR ancestor .cargo/config.toml");

    let src = init_synthetic_seed_repo(&[], "", &[(".cargo/config.toml", "[build]\n")]);
    let src_phys = std::fs::canonicalize(src.path()).expect("canonicalize src");
    let allow_file = root.join("allowlist.txt");
    std::fs::write(
        &allow_file,
        format!(".cargo/config.toml\n{SYNTHETIC_ALLOWLIST}"),
    )
    .expect("write allowlist");

    let shim_dir = root.join("cargo-shim-bin");
    write_fake_cargo_shim_1653(&shim_dir);
    let meta_log = root.join("meta.log");
    let check_log = root.join("check.log");
    let test_log = root.join("test.log");

    let res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--verify-cargo-check",
            "--verify-cargo-test",
        ])
        .current_dir(&poison_tmpdir)
        .env("TMPDIR", &poison_tmpdir)
        .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
        .env("SHIM_META_LOG", &meta_log)
        .env("SHIM_CHECK_LOG", &check_log)
        .env("SHIM_TEST_LOG", &test_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run rehearse-export.sh with poisoned TMPDIR");
    assert!(
        res.status.success(),
        "rehearse-export.sh with poisoned TMPDIR failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );

    // #1653: verify metadata, check, and test all ran under physical /tmp with zero ancestor .cargo directories.
    for (label, log_path) in [
        ("metadata", &meta_log),
        ("check", &check_log),
        ("test", &test_log),
    ] {
        let log = std::fs::read_to_string(log_path)
            .unwrap_or_else(|err| panic!("read {label} shim log: {err}"));
        let cwd_phys = log
            .lines()
            .find_map(|line| line.strip_prefix("CWD_PHYS="))
            .unwrap_or_else(|| panic!("missing CWD_PHYS in {label} log:\n{log}"));
        let cwd_path = Path::new(cwd_phys);
        assert!(
            cwd_path.starts_with(&sys_tmp),
            "{label} cwd must live under physical system /tmp ({}): {cwd_phys}",
            sys_tmp.display()
        );
        assert!(
            !cwd_path.starts_with(&poison_parent),
            "{label} cwd must not inherit poisoned TMPDIR tree ({}): {cwd_phys}",
            poison_parent.display()
        );
        for ancestor in cwd_path.ancestors().skip(1) {
            assert!(
                !ancestor.join(".cargo").exists(),
                "{label} cwd ancestor {} must not contain a .cargo directory (cwd={cwd_phys})",
                ancestor.display()
            );
        }
        if label != "metadata" {
            assert!(
                log.contains("CWD_HAS_POISON=no\n"),
                "{label} must never observe poisoned .cargo/config.toml:\n{log}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn regression_ancestor_cargo_config_refused_in_staged_verification_1654() {
    use std::os::unix::fs::PermissionsExt;

    // #1654: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script");
    let sys_tmp = std::fs::canonicalize("/tmp").expect("canonicalize /tmp");
    let tmp = tempfile::Builder::new()
        .prefix("rehearse-anc-1654-")
        .tempdir_in(&sys_tmp)
        .expect("create ancestor-.cargo test root under physical /tmp");
    let root = std::fs::canonicalize(tmp.path()).expect("canonicalize root");
    let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

    let which_mktemp = run_cmd("which", &["mktemp"], None);
    assert!(which_mktemp.status.success(), "which mktemp failed");
    let real_mktemp = String::from_utf8_lossy(&which_mktemp.stdout)
        .trim()
        .to_string();

    let src = init_synthetic_seed_repo(&[], "", &[(".cargo/config.toml", "[build]\n")]);
    let src_phys = std::fs::canonicalize(src.path()).expect("canonicalize src");
    let allow_file = root.join("allowlist.txt");
    std::fs::write(
        &allow_file,
        format!(".cargo/config.toml\n{SYNTHETIC_ALLOWLIST}"),
    )
    .expect("write allowlist");

    let cargo_shim_dir = root.join("cargo-shim-bin");
    write_fake_cargo_shim_1653(&cargo_shim_dir);

    // #1654: redirect only rehearse-export's top-level mktemp -d into SHIM_TMP_BASE under physical /tmp without adding production env hooks.
    let mktemp_shim_dir = root.join("mktemp-shim-bin");
    std::fs::create_dir_all(&mktemp_shim_dir).expect("mkdir mktemp shim dir");
    let mktemp_shim = mktemp_shim_dir.join("mktemp");
    script::write(
        &mktemp_shim,
        format!(
            "#!/bin/sh\n\
             set -eu\n\
             if [ \"${{1:-}}\" = \"-d\" ]; then\n\
                 case \"${{2:-}}\" in\n\
                     */rehearse-export.XXXXXX)\n\
                         exec \"{real_mktemp}\" -d \"${{SHIM_TMP_BASE}}/rehearse-export.XXXXXX\"\n\
                         ;;\n\
                 esac\n\
             fi\n\
             exec \"{real_mktemp}\" \"$@\"\n"
        ),
    )
    .expect("write mktemp shim");
    std::fs::set_permissions(&mktemp_shim, std::fs::Permissions::from_mode(0o755))
        .expect("chmod mktemp shim");

    // #1654: first export a clean tree outside any poisoned ancestor to exercise in-place --check-only --out cargo check/test paths.
    let clean_out = root.join("clean-out");
    let export_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--out",
            clean_out.to_str().expect("utf8 clean_out"),
        ])
        .current_dir(&root)
        .env("PATH", format!("{}:{orig_path}", cargo_shim_dir.display()))
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("export clean tree");
    assert!(
        export_res.status.success(),
        "baseline export failed:\n{}",
        String::from_utf8_lossy(&export_res.stderr)
    );

    let shimmed_path = format!(
        "{}:{}:{orig_path}",
        mktemp_shim_dir.display(),
        cargo_shim_dir.display()
    );

    // #1654: plant ancestor .cargo/config.toml and legacy .cargo/config trees and verify refusal before any cargo shim invocation.
    for (label, cfg_name) in [("config_toml", "config.toml"), ("legacy_config", "config")] {
        let poison_root = root.join(format!("poison-{label}"));
        let tmp_base = poison_root.join("nested/tmp");
        std::fs::create_dir_all(poison_root.join(".cargo")).expect("mkdir poison .cargo");
        std::fs::create_dir_all(&tmp_base).expect("mkdir tmp_base");
        std::fs::write(
            poison_root.join(".cargo").join(cfg_name),
            "[build]\nrustflags = [\"--ancestor-poison\"]\n",
        )
        .expect("write poisoned ancestor cargo config");

        let expected_path = poison_root.join(".cargo").join(cfg_name);
        let expected_diag = format!("ancestor Cargo config found at {}", expected_path.display());

        let any_log = root.join(format!("any-{label}.log"));
        let normal_res = Command::new(script_str)
            .args([
                "--repo",
                src_phys.to_str().expect("utf8 src"),
                "--allowlist",
                allow_file.to_str().expect("utf8 allow"),
                "--check-only",
                "--verify-cargo-check",
                "--verify-cargo-test",
            ])
            .current_dir(&root)
            .env("PATH", &shimmed_path)
            .env("SHIM_TMP_BASE", &tmp_base)
            .env("SHIM_ANY_CALL_LOG", &any_log)
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run normal staged ancestor-.cargo check");
        assert!(
            !normal_res.status.success(),
            "ancestor {cfg_name} must fail staged verification"
        );
        let normal_stderr = String::from_utf8_lossy(&normal_res.stderr);
        assert!(
            normal_stderr.contains(&expected_diag),
            "expected `{expected_diag}`, got: {normal_stderr}"
        );
        assert!(
            !any_log.exists(),
            "cargo shim must never be invoked on ancestor {cfg_name} refusal"
        );

        let never_out = root.join(format!("never-out-{label}"));
        let out_any_log = root.join(format!("out-any-{label}.log"));
        let out_res = Command::new(script_str)
            .args([
                "--repo",
                src_phys.to_str().expect("utf8 src"),
                "--allowlist",
                allow_file.to_str().expect("utf8 allow"),
                "--out",
                never_out.to_str().expect("utf8 never_out"),
                "--verify-cargo-test",
            ])
            .current_dir(&root)
            .env("PATH", &shimmed_path)
            .env("SHIM_TMP_BASE", &tmp_base)
            .env("SHIM_ANY_CALL_LOG", &out_any_log)
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run --out staged ancestor-.cargo check");
        assert!(!out_res.status.success());
        assert!(!never_out.exists(), "refused --out must not be created");
        assert!(
            !out_any_log.exists(),
            "cargo shim must never be invoked on --out ancestor {cfg_name} refusal"
        );

        // #1654: in-place --check-only --out runs metadata on clean_out, then must refuse check_ws and test_ws before cargo check/test.
        for (flag, env_key, log_name) in [
            (
                "--verify-cargo-check",
                "SHIM_CHECK_LOG",
                format!("inplace-check-{label}.log"),
            ),
            (
                "--verify-cargo-test",
                "SHIM_TEST_LOG",
                format!("inplace-test-{label}.log"),
            ),
        ] {
            let log_path = root.join(&log_name);
            let inplace_res = Command::new(script_str)
                .args([
                    "--repo",
                    src_phys.to_str().expect("utf8 src"),
                    "--allowlist",
                    allow_file.to_str().expect("utf8 allow"),
                    "--check-only",
                    "--out",
                    clean_out.to_str().expect("utf8 clean_out"),
                    flag,
                ])
                .current_dir(&root)
                .env("PATH", &shimmed_path)
                .env("SHIM_TMP_BASE", &tmp_base)
                .env(env_key, &log_path)
                .env("LC_ALL", "en_US.UTF-8")
                .env("LANG", "en_US.UTF-8")
                .env("LC_CTYPE", "en_US.UTF-8")
                .output()
                .expect("run in-place staged ancestor-.cargo check");
            assert!(
                !inplace_res.status.success(),
                "in-place {flag} must fail when staged tmp ancestor carries {cfg_name}"
            );
            let inplace_stderr = String::from_utf8_lossy(&inplace_res.stderr);
            assert!(
                inplace_stderr.contains(&expected_diag),
                "expected `{expected_diag}` for in-place {flag}, got: {inplace_stderr}"
            );
            assert!(
                !log_path.exists(),
                "cargo shim must not run for in-place {flag} on ancestor {cfg_name} refusal"
            );
        }
    }

    // #1654: symlinked ancestor .cargo directory and dangling .cargo/config.toml symlink must both refuse before cargo.
    let sym_dir_root = root.join("poison-sym-dir");
    let sym_dir_base = sym_dir_root.join("nested/tmp");
    let sym_target = root.join("sym-target");
    std::fs::create_dir_all(&sym_dir_base).expect("mkdir sym_dir_base");
    std::fs::create_dir_all(&sym_target).expect("mkdir sym_target");
    std::os::unix::fs::symlink(&sym_target, sym_dir_root.join(".cargo"))
        .expect("symlink ancestor .cargo");
    let sym_dir_log = root.join("sym-dir-any.log");
    let sym_dir_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--verify-cargo-check",
        ])
        .current_dir(&root)
        .env("PATH", &shimmed_path)
        .env("SHIM_TMP_BASE", &sym_dir_base)
        .env("SHIM_ANY_CALL_LOG", &sym_dir_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run symlinked ancestor .cargo test");
    assert!(!sym_dir_res.status.success());
    assert!(
        String::from_utf8_lossy(&sym_dir_res.stderr).contains("ancestor .cargo symlink found at"),
        "expected symlinked .cargo diagnostic, got: {}",
        String::from_utf8_lossy(&sym_dir_res.stderr)
    );
    assert!(!sym_dir_log.exists());

    let sym_file_root = root.join("poison-sym-file");
    let sym_file_base = sym_file_root.join("nested/tmp");
    std::fs::create_dir_all(sym_file_root.join(".cargo")).expect("mkdir sym_file .cargo");
    std::fs::create_dir_all(&sym_file_base).expect("mkdir sym_file_base");
    std::os::unix::fs::symlink(
        root.join("nonexistent-target.toml"),
        sym_file_root.join(".cargo/config.toml"),
    )
    .expect("symlink dangling config.toml");
    let sym_file_log = root.join("sym-file-any.log");
    let sym_file_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--verify-cargo-test",
        ])
        .current_dir(&root)
        .env("PATH", &shimmed_path)
        .env("SHIM_TMP_BASE", &sym_file_base)
        .env("SHIM_ANY_CALL_LOG", &sym_file_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run dangling ancestor .cargo/config.toml test");
    assert!(!sym_file_res.status.success());
    assert!(
        String::from_utf8_lossy(&sym_file_res.stderr).contains("ancestor Cargo config found at"),
        "expected dangling config.toml diagnostic, got: {}",
        String::from_utf8_lossy(&sym_file_res.stderr)
    );
    assert!(!sym_file_log.exists());

    // #1654: positive control proves clean ancestors, exported .cargo/config.toml, empty ancestor .cargo, and sibling CARGO_HOME all pass.
    let clean_root = root.join("clean-ancestors");
    let clean_base = clean_root.join("nested/tmp");
    std::fs::create_dir_all(clean_root.join(".cargo")).expect("mkdir empty ancestor .cargo");
    std::fs::create_dir_all(&clean_base).expect("mkdir clean_base");
    let fake_cargo_home = root.join("fake-cargo-home");
    std::fs::create_dir_all(fake_cargo_home.join(".cargo")).expect("mkdir fake_cargo_home .cargo");
    std::fs::write(
        fake_cargo_home.join("config.toml"),
        "[net]\noffline = true\n",
    )
    .expect("write fake CARGO_HOME config.toml");
    std::fs::write(
        fake_cargo_home.join(".cargo/config.toml"),
        "[net]\noffline = true\n",
    )
    .expect("write fake CARGO_HOME nested config.toml");

    let ok_check_log = root.join("ok-check.log");
    let ok_test_log = root.join("ok-test.log");
    let ok_res = Command::new(script_str)
        .args([
            "--repo",
            src_phys.to_str().expect("utf8 src"),
            "--allowlist",
            allow_file.to_str().expect("utf8 allow"),
            "--check-only",
            "--verify-cargo-check",
            "--verify-cargo-test",
        ])
        .current_dir(&root)
        .env("PATH", &shimmed_path)
        .env("SHIM_TMP_BASE", &clean_base)
        .env("CARGO_HOME", &fake_cargo_home)
        .env("SHIM_CHECK_LOG", &ok_check_log)
        .env("SHIM_TEST_LOG", &ok_test_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run positive ancestor-.cargo control");
    assert!(
        ok_res.status.success(),
        "clean ancestors with sibling CARGO_HOME must pass:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok_res.stdout),
        String::from_utf8_lossy(&ok_res.stderr)
    );
    for log_path in [&ok_check_log, &ok_test_log] {
        let log = std::fs::read_to_string(log_path).expect("read positive control cargo shim log");
        assert!(
            log.contains("CWD_HAS_CFG=yes\n"),
            "exported workspace .cargo/config.toml must remain present:\n{log}"
        );
    }
}
