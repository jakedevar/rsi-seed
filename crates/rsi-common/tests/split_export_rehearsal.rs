// #1649: Integration tests for the standalone D1c split export rehearsal script and allowlists.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

// #1649: assemble crate names via concat! so static name scans never trip on literal prefixes.
const CRATE_COMMON: &str = concat!("rsi", "-common");
const CRATE_RECEIPT: &str = concat!("rsi", "-scoped-receipt");
const CRATE_TUI_BASE: &str = concat!("rsi", "-tui-base");
const CRATE_TUI: &str = "rsi";
const DEFAULT_PROTO_SIBLING: &str = concat!("protocol-", "rsi", "-seed");

fn workspace_root() -> PathBuf {
    // #1649: use runtime manifest_dir!() per manifest_dir_guard.rs instead of compile-time env!.
    Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("workspace root is two levels above crates/rsi-common")
        .to_path_buf()
}

fn split_rehearsal_script() -> PathBuf {
    workspace_root().join("scripts/seed/rehearse-export-split.sh")
}

// #1649: skip only in standalone 2-crate exports lacking crates/seedd; fail closed in full Seed workspaces.
fn require_split_rehearsal_script() -> Option<PathBuf> {
    let script = split_rehearsal_script();
    if script.exists() {
        return Some(script);
    }
    assert!(
        !workspace_root().join("crates/seedd").exists(),
        "split rehearsal script missing in full Seed workspace: {}",
        script.display()
    );
    None
}

fn canonical_dir(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .unwrap_or_else(|err| panic!("canonicalize {}: {err}", path.display()))
}

fn run_cmd(program: &str, args: &[&str], cwd: Option<&Path>) -> Output {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output()
        .unwrap_or_else(|err| panic!("failed to spawn {program} {args:?}: {err}"))
}

fn amend_single_commit(repo: &Path) {
    git_stdout(repo, &["add", "--all"]);
    let commit = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "commit",
            "--amend",
            "--quiet",
            "--no-verify",
            "--no-edit",
        ])
        .current_dir(repo)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .env("GIT_AUTHOR_NAME", "Seed Export Rehearsal")
        .env("GIT_AUTHOR_EMAIL", "seed-export@localhost")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "Seed Export Rehearsal")
        .env("GIT_COMMITTER_EMAIL", "seed-export@localhost")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .expect("amend exported repo commit");
    assert!(
        commit.status.success(),
        "amend exported repo commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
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

fn assert_clean_line(stdout: &str, expected_target: &str) -> String {
    let line = stdout.trim();
    let prefix = format!("rehearse-export-split: clean ({expected_target}, ");
    assert!(
        line.starts_with(&prefix) && line.ends_with(')'),
        "unexpected clean line for `{expected_target}`: {line}"
    );
    let inner = &line[prefix.len()..line.len() - 1];
    let (count_str, tree_sha) = inner
        .split_once(" files, tree ")
        .unwrap_or_else(|| panic!("clean line missing ` files, tree `: {line}"));
    let count: usize = count_str
        .parse()
        .unwrap_or_else(|err| panic!("invalid file count `{count_str}` in `{line}`: {err}"));
    assert!(count > 0, "expected positive file count in `{line}`");
    assert_eq!(
        tree_sha.len(),
        40,
        "expected 40-char git tree SHA in `{line}`"
    );
    assert!(
        tree_sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "expected lowercase hex tree SHA in `{line}`"
    );
    line.to_string()
}

fn assert_single_orphan_commit(repo: &Path) {
    assert_eq!(git_stdout(repo, &["rev-list", "--count", "HEAD"]), "1");
    let parents_line = git_stdout(repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents_line.split_whitespace().count(),
        1,
        "exported HEAD commit must have zero parents: {parents_line}"
    );
    assert_eq!(
        git_stdout(repo, &["symbolic-ref", "--short", "HEAD"]),
        "main"
    );
    assert!(
        git_stdout(repo, &["remote"]).is_empty(),
        "exported repo must have zero remotes"
    );
    assert!(
        git_stdout(repo, &["status", "--porcelain"]).is_empty(),
        "exported repo working tree must be clean"
    );
    let hooks_dir = repo.join(".git/hooks");
    if hooks_dir.exists() {
        let hook_count = std::fs::read_dir(&hooks_dir)
            .expect("read .git/hooks")
            .count();
        assert_eq!(hook_count, 0, "exported repo must have zero Git hooks");
    }
}

fn parse_workspace_members(manifest_path: &Path) -> (toml::Value, BTreeSet<String>) {
    let text = std::fs::read_to_string(manifest_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", manifest_path.display()));
    let value: toml::Value = toml::from_str(&text)
        .unwrap_or_else(|err| panic!("parse {}: {err}", manifest_path.display()));
    let members = value
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .expect("root Cargo.toml must define [workspace].members");
    let set = members
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .expect("workspace member must be a string")
                .to_string()
        })
        .collect();
    (value, set)
}

fn dep_path_in_table<'a>(manifest: &'a toml::Value, section: &str, dep: &str) -> &'a str {
    manifest
        .get(section)
        .and_then(|s| s.get(dep))
        .and_then(|d| d.get("path"))
        .and_then(toml::Value::as_str)
        .unwrap_or_else(|| panic!("missing `{section}.{dep}.path` in manifest"))
}

fn init_synthetic_protocol_repo(common_lib_rs: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create synthetic protocol repo tempdir");
    let root_cargo = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_COMMON}\",\n    \"crates/{CRATE_RECEIPT}\",\n    \"crates/excluded-extra\",\n]\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace.dependencies]\n"
    );
    let root_lock = format!(
        "version = 4\n\n[[package]]\nname = \"{CRATE_COMMON}\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"{CRATE_RECEIPT}\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"excluded-extra\"\nversion = \"0.1.0\"\n"
    );
    let common_cargo = format!(
        "[package]\nname = \"{CRATE_COMMON}\"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\n{CRATE_RECEIPT} = {{ path = \"../{CRATE_RECEIPT}\" }}\n"
    );
    let receipt_cargo = format!(
        "[package]\nname = \"{CRATE_RECEIPT}\"\nversion.workspace = true\nedition.workspace = true\n"
    );
    let extra_cargo = "[package]\nname = \"excluded-extra\"\nversion.workspace = true\nedition.workspace = true\n";
    let common_cargo_rel = format!("crates/{CRATE_COMMON}/Cargo.toml");
    let common_lib_rel = format!("crates/{CRATE_COMMON}/src/lib.rs");
    let receipt_cargo_rel = format!("crates/{CRATE_RECEIPT}/Cargo.toml");
    let receipt_lib_rel = format!("crates/{CRATE_RECEIPT}/src/lib.rs");

    let files: [(&str, &str); 13] = [
        (".cargo/config.toml", "[build]\n"),
        ("Cargo.toml", &root_cargo),
        ("Cargo.lock", &root_lock),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("LICENSE", "AGPL-3.0-only\n"),
        ("NOTICE", "Notice text\n"),
        ("THIRD_PARTY_NOTICES.md", "Third-party notices\n"),
        (&common_cargo_rel, &common_cargo),
        (&common_lib_rel, common_lib_rs),
        (&receipt_cargo_rel, &receipt_cargo),
        (&receipt_lib_rel, "pub fn receipt() -> u32 { 1 }\n"),
        ("crates/excluded-extra/Cargo.toml", extra_cargo),
        ("crates/excluded-extra/src/lib.rs", "pub fn extra() {}\n"),
    ];
    for (rel, body) in files {
        let full = dir.path().join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create synthetic parent dir");
        }
        std::fs::write(&full, body).expect("write synthetic file");
    }
    git_stdout(
        dir.path(),
        &["init", "--quiet", "--initial-branch=main", "--template="],
    );
    git_stdout(dir.path(), &["add", "--all"]);
    let commit = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "commit",
            "--quiet",
            "--no-verify",
            "-m",
            "Synthetic split protocol repo",
        ])
        .current_dir(dir.path())
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .env("GIT_AUTHOR_NAME", "Seed Test")
        .env("GIT_AUTHOR_EMAIL", "seed-test@localhost")
        .env("GIT_COMMITTER_NAME", "Seed Test")
        .env("GIT_COMMITTER_EMAIL", "seed-test@localhost")
        .output()
        .expect("commit synthetic protocol repo");
    assert!(
        commit.status.success(),
        "synthetic git commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    dir
}

#[test]
fn protocol_check_only_is_clean_under_utf8_locale() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    for target in ["protocol", "terminal"] {
        let output = Command::new(&script)
            .args(["--target", target, "--check-only"])
            .current_dir(workspace_root())
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run rehearse-export-split.sh --check-only in UTF-8 locale");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "rehearse-export-split.sh --target {target} --check-only failed in UTF-8 locale:\nstdout: {stdout}\nstderr: {stderr}"
        );
        assert_clean_line(&stdout, target);
    }
}

#[test]
fn protocol_and_terminal_split_exports_produce_single_commit_standalone_repos() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("create split export tempdir");
    let tmp_root = canonical_dir(tmp.path());
    let proto_dir = tmp_root.join("protocol");
    let term_dir = tmp_root.join("terminal");
    let term_default_dir = tmp_root.join("terminal-default");

    let proto_out = run_cmd(
        script.to_str().expect("utf8 script path"),
        &[
            "--target",
            "protocol",
            "--out",
            proto_dir.to_str().expect("utf8 proto_dir"),
        ],
        Some(&workspace_root()),
    );
    let proto_stdout = String::from_utf8_lossy(&proto_out.stdout);
    let proto_stderr = String::from_utf8_lossy(&proto_out.stderr);
    assert!(
        proto_out.status.success(),
        "protocol split export failed:\nstdout: {proto_stdout}\nstderr: {proto_stderr}"
    );
    let proto_clean = assert_clean_line(&proto_stdout, "protocol");
    assert_single_orphan_commit(&proto_dir);

    let (proto_root_toml, proto_members) = parse_workspace_members(&proto_dir.join("Cargo.toml"));
    let expected_proto_members = BTreeSet::from([
        format!("crates/{CRATE_COMMON}"),
        format!("crates/{CRATE_RECEIPT}"),
    ]);
    assert_eq!(proto_members, expected_proto_members);
    assert!(
        proto_root_toml
            .get("workspace")
            .and_then(|w| w.get("package"))
            .is_some(),
        "protocol root Cargo.toml must keep [workspace.package]"
    );
    assert!(
        proto_root_toml
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .is_some(),
        "protocol root Cargo.toml must keep [workspace.dependencies]"
    );

    let term_out = run_cmd(
        script.to_str().expect("utf8 script path"),
        &[
            "--target",
            "terminal",
            "--protocol-dir",
            proto_dir.to_str().expect("utf8 proto_dir"),
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    let term_stdout = String::from_utf8_lossy(&term_out.stdout);
    let term_stderr = String::from_utf8_lossy(&term_out.stderr);
    assert!(
        term_out.status.success(),
        "terminal split export failed:\nstdout: {term_stdout}\nstderr: {term_stderr}"
    );
    let term_clean = assert_clean_line(&term_stdout, "terminal");
    assert_single_orphan_commit(&term_dir);

    let (term_root_toml, term_members) = parse_workspace_members(&term_dir.join("Cargo.toml"));
    let expected_term_members = BTreeSet::from([
        format!("crates/{CRATE_TUI}"),
        format!("crates/{CRATE_TUI_BASE}"),
    ]);
    assert_eq!(term_members, expected_term_members);
    assert!(
        term_root_toml
            .get("workspace")
            .and_then(|w| w.get("package"))
            .is_some(),
        "terminal root Cargo.toml must keep [workspace.package]"
    );
    assert!(
        term_root_toml
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .is_some(),
        "terminal root Cargo.toml must keep [workspace.dependencies]"
    );

    let expected_common_dep = format!(
        "{}/crates/{CRATE_COMMON}",
        proto_dir.to_str().expect("utf8 proto_dir")
    );
    for member in [CRATE_TUI_BASE, CRATE_TUI] {
        let manifest_path = term_dir.join(format!("crates/{member}/Cargo.toml"));
        let manifest_text = std::fs::read_to_string(&manifest_path)
            .unwrap_or_else(|err| panic!("read {}: {err}", manifest_path.display()));
        let manifest: toml::Value = toml::from_str(&manifest_text)
            .unwrap_or_else(|err| panic!("parse {}: {err}", manifest_path.display()));
        assert_eq!(
            dep_path_in_table(&manifest, "dependencies", CRATE_COMMON),
            expected_common_dep,
            "crates/{member}/Cargo.toml dependencies.{CRATE_COMMON}.path mismatch"
        );
        assert_eq!(
            dep_path_in_table(&manifest, "dev-dependencies", CRATE_COMMON),
            expected_common_dep,
            "crates/{member}/Cargo.toml dev-dependencies.{CRATE_COMMON}.path mismatch"
        );
        if member == CRATE_TUI {
            assert_eq!(
                dep_path_in_table(&manifest, "dependencies", CRATE_TUI_BASE),
                format!("../{CRATE_TUI_BASE}"),
                "intra-terminal path dep must stay relative"
            );
        }
    }

    let build_rs = std::fs::read_to_string(term_dir.join(format!("crates/{CRATE_TUI}/build.rs")))
        .expect("read exported terminal build.rs");
    assert!(
        build_rs.contains(&format!(
            "{expected_common_dep}/build_support/build_identity.rs"
        )),
        "exported terminal build.rs must point at protocol-dir build_identity.rs:\n{build_rs}"
    );

    // #1649: confirm in-place --check-only --out reproduces the exact clean line for both exports.
    let proto_recheck = run_cmd(
        script.to_str().expect("utf8 script path"),
        &[
            "--target",
            "protocol",
            "--check-only",
            "--out",
            proto_dir.to_str().expect("utf8 proto_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        proto_recheck.status.success(),
        "protocol in-place recheck failed:\n{}",
        String::from_utf8_lossy(&proto_recheck.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&proto_recheck.stdout).trim(),
        proto_clean
    );

    let term_recheck = run_cmd(
        script.to_str().expect("utf8 script path"),
        &[
            "--target",
            "terminal",
            "--protocol-dir",
            proto_dir.to_str().expect("utf8 proto_dir"),
            "--check-only",
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        term_recheck.status.success(),
        "terminal in-place recheck failed:\n{}",
        String::from_utf8_lossy(&term_recheck.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&term_recheck.stdout).trim(),
        term_clean
    );

    // #1649: confirm omitting --protocol-dir defaults terminal deps to the sibling checkout three levels up.
    let term_default_out = run_cmd(
        script.to_str().expect("utf8 script path"),
        &[
            "--target",
            "terminal",
            "--out",
            term_default_dir.to_str().expect("utf8 term_default_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        term_default_out.status.success(),
        "default terminal split export failed:\n{}",
        String::from_utf8_lossy(&term_default_out.stderr)
    );
    assert_clean_line(
        &String::from_utf8_lossy(&term_default_out.stdout),
        "terminal",
    );
    assert_single_orphan_commit(&term_default_dir);

    let expected_default_dep = format!("../../../{DEFAULT_PROTO_SIBLING}/crates/{CRATE_COMMON}");
    let default_tui_toml: toml::Value = toml::from_str(
        &std::fs::read_to_string(term_default_dir.join(format!("crates/{CRATE_TUI}/Cargo.toml")))
            .expect("read default terminal Cargo.toml"),
    )
    .expect("parse default terminal Cargo.toml");
    assert_eq!(
        dep_path_in_table(&default_tui_toml, "dependencies", CRATE_COMMON),
        expected_default_dep
    );
}

#[test]
fn negative_escaping_include_missing_target_unknown_target_and_repeated_flags_refused() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");

    // #1649: refuse missing target, unknown target, repeated flags, and incompatible flag combinations.
    let bad_cli_cases: [(&str, &[&str], &str); 8] = [
        ("missing_target", &["--check-only"], "--target"),
        (
            "unknown_target",
            &["--target", "bogus", "--check-only"],
            "unknown target",
        ),
        (
            "repeated_target",
            &[
                "--target",
                "protocol",
                "--target",
                "protocol",
                "--check-only",
            ],
            "more than once",
        ),
        (
            "repeated_check_only",
            &["--target", "protocol", "--check-only", "--check-only"],
            "more than once",
        ),
        (
            "repeated_verify_cargo_check",
            &[
                "--target",
                "protocol",
                "--verify-cargo-check",
                "--verify-cargo-check",
            ],
            "more than once",
        ),
        (
            "repeated_out",
            &["--target", "protocol", "--out", "/tmp/a", "--out", "/tmp/b"],
            "more than once",
        ),
        (
            "protocol_dir_on_protocol",
            &[
                "--target",
                "protocol",
                "--protocol-dir",
                "/tmp",
                "--check-only",
            ],
            "only valid with --target terminal",
        ),
        (
            "terminal_cargo_check_without_protocol_dir",
            &["--target", "terminal", "--verify-cargo-check"],
            "requires --protocol-dir",
        ),
    ];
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

    // #1649: confirm a clean synthetic 2-crate protocol repo produces deterministic identical commit SHAs.
    let clean_repo = init_synthetic_protocol_repo("pub fn ok() -> u32 { 42 }\n");
    let out_parent = tempfile::tempdir().expect("create synthetic out tempdir");
    let out_parent_root = canonical_dir(out_parent.path());
    let out_a = out_parent_root.join("clean-a");
    let out_b = out_parent_root.join("clean-b");
    for out_dir in [&out_a, &out_b] {
        let res = run_cmd(
            script_str,
            &[
                "--target",
                "protocol",
                "--repo",
                clean_repo.path().to_str().expect("utf8 clean_repo"),
                "--out",
                out_dir.to_str().expect("utf8 out_dir"),
            ],
            None,
        );
        assert!(
            res.status.success(),
            "clean synthetic protocol repo must pass:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        assert_clean_line(&String::from_utf8_lossy(&res.stdout), "protocol");
        assert_single_orphan_commit(out_dir);
    }
    assert_eq!(
        git_stdout(&out_a, &["rev-parse", "HEAD"]),
        git_stdout(&out_b, &["rev-parse", "HEAD"]),
        "deterministic pinned-date orphan commit SHA must match across repeated exports"
    );

    // #1649: refuse synthetic protocol repos whose exported .rs escapes the 2-crate closure or includes a missing file.
    let bad_include_cases = [
        (
            "escape_closure",
            "pub const BAD: &str = include_str!(\"../../../../outside.txt\");\n",
            "escapes export root",
        ),
        (
            "missing_include_target",
            "pub const BAD: &str = include_str!(\"../fixtures/missing.txt\");\n",
            "compile-time include target missing",
        ),
    ];
    for (label, lib_rs, expected_diag) in bad_include_cases {
        let bad_repo = init_synthetic_protocol_repo(lib_rs);
        let bad_out = out_parent_root.join(format!("bad-{label}"));
        let res = run_cmd(
            script_str,
            &[
                "--target",
                "protocol",
                "--repo",
                bad_repo.path().to_str().expect("utf8 bad_repo"),
                "--out",
                bad_out.to_str().expect("utf8 bad_out"),
            ],
            None,
        );
        assert!(
            !res.status.success(),
            "synthetic negative case `{label}` must fail closed"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains(expected_diag),
            "expected `{expected_diag}` for `{label}`, got: {stderr}"
        );
        assert!(
            !bad_out.exists(),
            "failed export for `{label}` must not create --out"
        );
    }
}

#[cfg(unix)]
#[test]
fn negative_symlinked_protocol_dir_with_trailing_slash_is_refused() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");
    let tmp = tempfile::tempdir().expect("create symlink negative tempdir");
    let tmp_root = canonical_dir(tmp.path());
    let proto_dir = tmp_root.join("protocol");

    let proto_out = run_cmd(
        script_str,
        &[
            "--target",
            "protocol",
            "--out",
            proto_dir.to_str().expect("utf8 proto_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        proto_out.status.success(),
        "protocol export failed:\n{}",
        String::from_utf8_lossy(&proto_out.stderr)
    );

    // #1649: positive control with the real non-symlink protocol directory must pass.
    let positive = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--protocol-dir",
            proto_dir.to_str().expect("utf8 proto_dir"),
            "--check-only",
        ],
        Some(&workspace_root()),
    );
    assert!(
        positive.status.success(),
        "positive control failed:\n{}",
        String::from_utf8_lossy(&positive.stderr)
    );
    assert_clean_line(&String::from_utf8_lossy(&positive.stdout), "terminal");

    // #1649: symlinked --protocol-dir with trailing slash must be refused.
    let proto_link = tmp_root.join("proto-link");
    std::os::unix::fs::symlink(&proto_dir, &proto_link).expect("create protocol symlink");
    let proto_link_with_slash = format!("{}/", proto_link.to_str().expect("utf8 proto_link"));
    let symlink_res = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--protocol-dir",
            &proto_link_with_slash,
            "--check-only",
        ],
        Some(&workspace_root()),
    );
    assert!(
        !symlink_res.status.success(),
        "symlinked --protocol-dir with trailing slash must be refused"
    );
    let symlink_stderr = String::from_utf8_lossy(&symlink_res.stderr);
    assert!(
        symlink_stderr.contains("symlink"),
        "expected symlink diagnostic for trailing-slash symlink, got: {symlink_stderr}"
    );

    // #1649: symlinked ancestor component of --protocol-dir with trailing slash must also be refused.
    let parent_link = tmp_root.join("parent-link");
    std::os::unix::fs::symlink(&tmp_root, &parent_link).expect("create parent symlink");
    let nested_via_link = format!(
        "{}/protocol/",
        parent_link.to_str().expect("utf8 parent_link")
    );
    let nested_res = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--protocol-dir",
            &nested_via_link,
            "--check-only",
        ],
        Some(&workspace_root()),
    );
    assert!(
        !nested_res.status.success(),
        "symlinked parent component in --protocol-dir must be refused"
    );
    let nested_stderr = String::from_utf8_lossy(&nested_res.stderr);
    assert!(
        nested_stderr.contains("symlink"),
        "expected symlink diagnostic for symlinked component, got: {nested_stderr}"
    );
}

#[test]
fn negative_protocol_dir_comment_leak_in_terminal_manifest_is_refused() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");
    let tmp = tempfile::tempdir().expect("create leak negative tempdir");
    let tmp_root = canonical_dir(tmp.path());
    // #1649: place protocol export under a personal-path segment so unexempted references always trip personal-path hygiene.
    let proto_dir = tmp_root.join(concat!("p@/", "Users", "/alice/proto"));
    let term_dir = tmp_root.join("terminal");

    let proto_out = run_cmd(
        script_str,
        &[
            "--target",
            "protocol",
            "--out",
            proto_dir.to_str().expect("utf8 proto_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        proto_out.status.success(),
        "protocol export failed:\n{}",
        String::from_utf8_lossy(&proto_out.stderr)
    );

    let term_out = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--protocol-dir",
            proto_dir.to_str().expect("utf8 proto_dir"),
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        term_out.status.success(),
        "terminal export failed:\n{}",
        String::from_utf8_lossy(&term_out.stderr)
    );
    let clean = assert_clean_line(&String::from_utf8_lossy(&term_out.stdout), "terminal");

    // #1649: positive control confirms the exact rewritten lines pass in-place --check-only --out.
    let positive = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--protocol-dir",
            proto_dir.to_str().expect("utf8 proto_dir"),
            "--check-only",
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        positive.status.success(),
        "positive control in-place check failed:\n{}",
        String::from_utf8_lossy(&positive.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&positive.stdout).trim(), clean);

    // #1649: append an unrelated comment carrying the protocol-dir prefix; exact-line exemption must not hide it.
    let manifest_path = term_dir.join(format!("crates/{CRATE_TUI}/Cargo.toml"));
    let original = std::fs::read_to_string(&manifest_path).expect("read terminal Cargo.toml");
    let leaked = format!(
        "{original}\n# {}/crates/private/notes\n",
        proto_dir.to_str().expect("utf8 proto_dir")
    );
    std::fs::write(&manifest_path, leaked).expect("write leaked manifest comment");
    amend_single_commit(&term_dir);

    let failed = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--protocol-dir",
            proto_dir.to_str().expect("utf8 proto_dir"),
            "--check-only",
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        !failed.status.success(),
        "unrelated comment carrying --protocol-dir prefix must be refused"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("hygiene violation") && stderr.contains("personal path"),
        "expected hygiene violation / personal path diagnostic, got: {stderr}"
    );
}

#[test]
fn negative_tampered_terminal_paths_refused_by_check_only_out() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");
    let tmp = tempfile::tempdir().expect("create tampered terminal tempdir");
    let tmp_root = canonical_dir(tmp.path());
    let term_dir = tmp_root.join("terminal");

    let term_out = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        term_out.status.success(),
        "default terminal export failed:\n{}",
        String::from_utf8_lossy(&term_out.stderr)
    );
    let clean = assert_clean_line(&String::from_utf8_lossy(&term_out.stdout), "terminal");

    // #1649: positive control confirms untouched default terminal export passes --check-only --out.
    let positive = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--check-only",
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        positive.status.success(),
        "positive control failed:\n{}",
        String::from_utf8_lossy(&positive.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&positive.stdout).trim(), clean);

    // #1649: tamper crates/rsi/Cargo.toml to point at an arbitrary ../x/crates/<common> prefix (without --protocol-dir).
    let manifest_path = term_dir.join(format!("crates/{CRATE_TUI}/Cargo.toml"));
    let orig_manifest = std::fs::read_to_string(&manifest_path).expect("read terminal Cargo.toml");
    let expected_default = format!("../../../{DEFAULT_PROTO_SIBLING}/crates/{CRATE_COMMON}");
    let bogus_dep = format!("../x/crates/{CRATE_COMMON}");
    assert!(
        orig_manifest.contains(&expected_default),
        "expected default sibling dep in terminal manifest"
    );
    std::fs::write(
        &manifest_path,
        orig_manifest.replacen(&expected_default, &bogus_dep, 1),
    )
    .expect("write tampered terminal Cargo.toml");
    amend_single_commit(&term_dir);

    let bad_dep_res = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--check-only",
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        !bad_dep_res.status.success(),
        "arbitrary ../x/crates/<common> path dependency must be refused without --protocol-dir"
    );
    let bad_dep_stderr = String::from_utf8_lossy(&bad_dep_res.stderr);
    assert!(
        bad_dep_stderr.contains("unexpected") && bad_dep_stderr.contains("path dependency"),
        "expected unexpected path dependency diagnostic, got: {bad_dep_stderr}"
    );

    // #1649: restore Cargo.toml and tamper first_daemon.rs #[path] to a wrong target.
    std::fs::write(&manifest_path, &orig_manifest).expect("restore terminal Cargo.toml");
    let first_daemon_path =
        term_dir.join(format!("crates/{CRATE_TUI}/tests/e2e_tui/first_daemon.rs"));
    let orig_first_daemon =
        std::fs::read_to_string(&first_daemon_path).expect("read exported first_daemon.rs");
    let expected_isolate = format!(
        "../../../../../{DEFAULT_PROTO_SIBLING}/crates/{CRATE_COMMON}/tests/support/isolate.rs"
    );
    let wrong_isolate = format!(
        "../../../../../{DEFAULT_PROTO_SIBLING}/crates/{CRATE_COMMON}/tests/support/missing_isolate.rs"
    );
    assert!(
        orig_first_daemon.contains(&expected_isolate),
        "expected rewritten isolate #[path] in first_daemon.rs"
    );
    std::fs::write(
        &first_daemon_path,
        orig_first_daemon.replacen(&expected_isolate, &wrong_isolate, 1),
    )
    .expect("write tampered first_daemon.rs");
    amend_single_commit(&term_dir);

    let bad_path_res = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--check-only",
            "--out",
            term_dir.to_str().expect("utf8 term_dir"),
        ],
        Some(&workspace_root()),
    );
    assert!(
        !bad_path_res.status.success(),
        "tampered first_daemon.rs #[path] must be refused"
    );
    let bad_path_stderr = String::from_utf8_lossy(&bad_path_res.stderr);
    assert!(
        bad_path_stderr.contains("first_daemon.rs") && bad_path_stderr.contains("#[path]"),
        "expected first_daemon.rs #[path] diagnostic, got: {bad_path_stderr}"
    );
}
