//! #9592: End-to-end integration tests for the Seed explicit source allowlist,
//! pure-Bash fresh-history export rehearsal script, and registry-independent
//! standalone export scanner.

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

fn run_cmd(program: &str, args: &[&str], cwd: Option<&Path>) -> Output {
    let mut cmd = Command::new(program);
    cmd.args(args);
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
fn fresh_history_export_rehearsal_produces_clean_single_commit_seed_repo() {
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let out_dir = out_parent.path().join("seed-export");
    let script = rehearsal_script();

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
    let src = init_synthetic_seed_repo(&[], "", &[]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let out_dir = out_parent.path().join("exported");
    let script = rehearsal_script();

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
        stderr.contains(".claude"),
        "expected diagnostic naming .claude, got: {stderr}"
    );

    let findings = scan_standalone_tree(&out_dir, &StandaloneOptions::for_seed_source_tree())
        .expect("scanner reads planted tree");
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
    let script = rehearsal_script();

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

    let script = rehearsal_script();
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
    let script = rehearsal_script();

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
    // #9592: Codex review fix #2 — --check-only must reject incomplete exports containing only LICENSE.
    let incomplete = init_synthetic_repo(&[("LICENSE", "AGPL-3.0-only\n")]);
    let script = rehearsal_script();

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
    // #9592: Codex review fix #3 — #[cfg(any(test, unix))] compiles in real production builds and must never be exempted.
    let fake_tok = concat!("sk-ant-", "api03-CfgAnyUnixProdSecret12345");
    let fake_home = concat!("/", "home", "/alice/cfg-any-prod-leak");
    let script = rehearsal_script();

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
    // #9592: Codex review fix #5 — symlinked .git must fail closed in both rehearse-export.sh and export_scan.
    let src = init_synthetic_seed_repo(&[], "", &[]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let out_dir = out_parent.path().join("exported");
    let script = rehearsal_script();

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
    let script = rehearsal_script();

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
    // #9592: Round-2 Codex review — relative home/<user>/ paths must be redacted in both Rust reports and rehearse-export.sh stderr.
    let rel_home_file = concat!("home/", "alice/notes.txt");
    let src = init_synthetic_seed_repo(&[], "", &[(rel_home_file, "clean body\n")]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    let allow_with_home = format!("{SYNTHETIC_ALLOWLIST}{rel_home_file}\n");
    std::fs::write(&allow_file, allow_with_home).expect("write allowlist with relative home path");
    let out_dir = out_parent.path().join("exported");
    let script = rehearsal_script();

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
    // #9592: Round-2 Codex review — verify atomic sibling publication leaves zero staging leftovers
    // #9592: for pre-existing empty --out, and verify the no-jq awk parser ignores decoy descriptions.
    let src = init_synthetic_seed_repo(&[], "", &[]);
    let out_parent = tempfile::tempdir().expect("create export tempdir");
    let allow_file = out_parent.path().join("allowlist.txt");
    std::fs::write(&allow_file, SYNTHETIC_ALLOWLIST).expect("write allowlist");
    let pre_empty_out = out_parent.path().join("pre-existing-empty");
    std::fs::create_dir(&pre_empty_out).expect("create pre-existing empty --out");
    let script = rehearsal_script();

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
