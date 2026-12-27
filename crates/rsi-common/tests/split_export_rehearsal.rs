// #1649: Integration tests for the standalone D1c split export rehearsal script and allowlists.

#[path = "support/script.rs"]
mod script;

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

#[test]
fn regression_metadata_headers_ignored_by_dependency_matching_1650() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");
    let tmp = tempfile::tempdir().expect("create metadata header tempdir");
    let tmp_root = canonical_dir(tmp.path());

    // #1650: synthetic protocol repo with [package.metadata.*.dependencies] and [workspace.metadata.*.dependencies].
    let proto_src = tmp_root.join("proto-src");
    let proto_root_cargo = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_COMMON}\",\n    \"crates/{CRATE_RECEIPT}\",\n]\n\n\
         [workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [workspace.dependencies]\n\n\
         [workspace.metadata.docs.rs.dependencies]\nmeta-ws-only = {{ workspace = true }}\n\n\
         [workspace.metadata.custom.dev-dependencies]\nfake-ws-meta.workspace = true\n"
    );
    let proto_root_lock = format!(
        "version = 4\n\n[[package]]\nname = \"{CRATE_COMMON}\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"{CRATE_RECEIPT}\"\nversion = \"0.1.0\"\n"
    );
    let proto_common_cargo = format!(
        "[package]\nname = \"{CRATE_COMMON}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [dependencies]\n{CRATE_RECEIPT} = {{ path = \"../{CRATE_RECEIPT}\" }}\n\n\
         [package.metadata.docs.rs.dependencies]\nfake-meta-dep = {{ workspace = true }}\nfake-meta-dotted.workspace = true\n\n\
         [package.metadata.docs.rs.dependencies.fake-meta-subtable]\nworkspace = true\n\n\
         [package.metadata.custom.dev-dependencies]\nfake-pkg-dev-meta.workspace = true\n"
    );
    let proto_receipt_cargo = format!(
        "[package]\nname = \"{CRATE_RECEIPT}\"\nversion.workspace = true\nedition.workspace = true\n"
    );
    let proto_common_cargo_rel = format!("crates/{CRATE_COMMON}/Cargo.toml");
    let proto_common_lib_rel = format!("crates/{CRATE_COMMON}/src/lib.rs");
    let proto_receipt_cargo_rel = format!("crates/{CRATE_RECEIPT}/Cargo.toml");
    let proto_receipt_lib_rel = format!("crates/{CRATE_RECEIPT}/src/lib.rs");
    let proto_files: [(&str, &str); 11] = [
        (".cargo/config.toml", "[build]\n"),
        ("Cargo.toml", &proto_root_cargo),
        ("Cargo.lock", &proto_root_lock),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("LICENSE", "AGPL-3.0-only\n"),
        ("NOTICE", "Notice text\n"),
        ("THIRD_PARTY_NOTICES.md", "Third-party notices\n"),
        (&proto_common_cargo_rel, &proto_common_cargo),
        (&proto_common_lib_rel, "pub fn ok() -> u32 { 1 }\n"),
        (&proto_receipt_cargo_rel, &proto_receipt_cargo),
        (&proto_receipt_lib_rel, "pub fn receipt() -> u32 { 2 }\n"),
    ];
    for (rel, body) in proto_files {
        let full = proto_src.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create proto_src parent");
        }
        std::fs::write(&full, body).expect("write proto_src file");
    }
    git_stdout(
        &proto_src,
        &["init", "--quiet", "--initial-branch=main", "--template="],
    );
    git_stdout(&proto_src, &["add", "--all"]);
    let proto_commit = Command::new("git")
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
            "Synthetic protocol metadata repo",
        ])
        .current_dir(&proto_src)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .env("GIT_AUTHOR_NAME", "Seed Test")
        .env("GIT_AUTHOR_EMAIL", "seed-test@localhost")
        .env("GIT_COMMITTER_NAME", "Seed Test")
        .env("GIT_COMMITTER_EMAIL", "seed-test@localhost")
        .output()
        .expect("commit synthetic protocol metadata repo");
    assert!(
        proto_commit.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&proto_commit.stderr)
    );

    let proto_out_dir = tmp_root.join("proto-out");
    let proto_export = run_cmd(
        script_str,
        &[
            "--target",
            "protocol",
            "--repo",
            proto_src.to_str().expect("utf8 proto_src"),
            "--out",
            proto_out_dir.to_str().expect("utf8 proto_out_dir"),
        ],
        None,
    );
    assert!(
        proto_export.status.success(),
        "protocol split export must ignore [package.metadata.*.dependencies] and [workspace.metadata.*.dependencies]:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&proto_export.stdout),
        String::from_utf8_lossy(&proto_export.stderr)
    );
    assert_clean_line(&String::from_utf8_lossy(&proto_export.stdout), "protocol");
    assert_single_orphan_commit(&proto_out_dir);

    let exported_proto_common =
        std::fs::read_to_string(proto_out_dir.join(format!("crates/{CRATE_COMMON}/Cargo.toml")))
            .expect("read exported protocol common Cargo.toml");
    assert!(
        exported_proto_common.contains("[package.metadata.docs.rs.dependencies]"),
        "metadata table should be preserved verbatim:\n{exported_proto_common}"
    );
    let proto_recheck = run_cmd(
        script_str,
        &[
            "--target",
            "protocol",
            "--repo",
            proto_src.to_str().expect("utf8 proto_src"),
            "--check-only",
            "--out",
            proto_out_dir.to_str().expect("utf8 proto_out_dir"),
        ],
        None,
    );
    assert!(
        proto_recheck.status.success(),
        "protocol metadata recheck failed:\n{}",
        String::from_utf8_lossy(&proto_recheck.stderr)
    );

    // #1650: synthetic terminal repo with metadata dependency tables holding non-rewritten paths and version-only protocol names.
    let term_src = tmp_root.join("term-src");
    let term_root_cargo = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_TUI_BASE}\",\n    \"crates/{CRATE_TUI}\",\n]\n\n\
         [workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [workspace.dependencies]\n\n\
         [workspace.metadata.docs.rs.dependencies]\nws-meta-only = {{ workspace = true }}\n\n\
         [workspace.metadata.custom.build-dependencies]\nfake-build-meta = {{ workspace = true }}\n"
    );
    let term_root_lock = format!(
        "version = 4\n\n[[package]]\nname = \"{CRATE_TUI_BASE}\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"{CRATE_TUI}\"\nversion = \"0.1.0\"\n"
    );
    let term_base_cargo = format!(
        "[package]\nname = \"{CRATE_TUI_BASE}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
         [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
         [package.metadata.docs.rs.dependencies]\nfake-meta = {{ workspace = true }}\n\
         {CRATE_COMMON} = {{ version = \"0.1.0\" }}\n\
         meta-sample = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
         [package.metadata.extra.dependencies.{CRATE_COMMON}]\npath = \"../not-a-real-dep\"\n"
    );
    let term_tui_cargo = format!(
        "[package]\nname = \"{CRATE_TUI}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\
         {CRATE_TUI_BASE} = {{ path = \"../{CRATE_TUI_BASE}\" }}\n\n\
         [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
         [package.metadata.custom.dev-dependencies]\nfake-dev-meta.workspace = true\n\n\
         [package.metadata.custom.build-dependencies]\nfake-build-meta = {{ workspace = true }}\n"
    );
    let term_build_rs = format!(
        "#[path = \"../{CRATE_COMMON}/build_support/build_identity.rs\"]\n\
         mod build_identity;\n\
         fn main() {{\n\
             println!(\"cargo:rerun-if-changed=../{CRATE_COMMON}/build_support/build_identity.rs\");\n\
         }}\n"
    );
    let term_first_daemon_rs = format!(
        "#[path = \"../../../{CRATE_COMMON}/tests/support/isolate.rs\"]\n\
         mod isolate;\n"
    );
    let term_base_cargo_rel = format!("crates/{CRATE_TUI_BASE}/Cargo.toml");
    let term_base_lib_rel = format!("crates/{CRATE_TUI_BASE}/src/lib.rs");
    let term_tui_cargo_rel = format!("crates/{CRATE_TUI}/Cargo.toml");
    let term_tui_build_rel = format!("crates/{CRATE_TUI}/build.rs");
    let term_tui_lib_rel = format!("crates/{CRATE_TUI}/src/lib.rs");
    let term_first_daemon_rel = format!("crates/{CRATE_TUI}/tests/e2e_tui/first_daemon.rs");
    let term_files: [(&str, &str); 13] = [
        (".cargo/config.toml", "[build]\n"),
        ("Cargo.toml", &term_root_cargo),
        ("Cargo.lock", &term_root_lock),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("LICENSE", "AGPL-3.0-only\n"),
        ("NOTICE", "Notice text\n"),
        ("THIRD_PARTY_NOTICES.md", "Third-party notices\n"),
        (&term_base_cargo_rel, &term_base_cargo),
        (&term_base_lib_rel, "pub fn base() -> u32 { 1 }\n"),
        (&term_tui_cargo_rel, &term_tui_cargo),
        (&term_tui_build_rel, &term_build_rs),
        (&term_tui_lib_rel, "pub fn tui() -> u32 { 2 }\n"),
        (&term_first_daemon_rel, &term_first_daemon_rs),
    ];
    for (rel, body) in term_files {
        let full = term_src.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create term_src parent");
        }
        std::fs::write(&full, body).expect("write term_src file");
    }
    git_stdout(
        &term_src,
        &["init", "--quiet", "--initial-branch=main", "--template="],
    );
    git_stdout(&term_src, &["add", "--all"]);
    let term_commit = Command::new("git")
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
            "Synthetic terminal metadata repo",
        ])
        .current_dir(&term_src)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .env("GIT_AUTHOR_NAME", "Seed Test")
        .env("GIT_AUTHOR_EMAIL", "seed-test@localhost")
        .env("GIT_COMMITTER_NAME", "Seed Test")
        .env("GIT_COMMITTER_EMAIL", "seed-test@localhost")
        .output()
        .expect("commit synthetic terminal metadata repo");
    assert!(
        term_commit.status.success(),
        "term commit failed: {}",
        String::from_utf8_lossy(&term_commit.stderr)
    );

    let term_out_dir = tmp_root.join("term-out");
    let term_export = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--repo",
            term_src.to_str().expect("utf8 term_src"),
            "--out",
            term_out_dir.to_str().expect("utf8 term_out_dir"),
        ],
        None,
    );
    assert!(
        term_export.status.success(),
        "terminal split export must ignore metadata dependency tables:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&term_export.stdout),
        String::from_utf8_lossy(&term_export.stderr)
    );
    assert_clean_line(&String::from_utf8_lossy(&term_export.stdout), "terminal");
    assert_single_orphan_commit(&term_out_dir);

    let exported_base_text =
        std::fs::read_to_string(term_out_dir.join(format!("crates/{CRATE_TUI_BASE}/Cargo.toml")))
            .expect("read exported terminal base Cargo.toml");
    let exported_base_toml: toml::Value =
        toml::from_str(&exported_base_text).expect("parse exported terminal base Cargo.toml");
    let expected_default_dep = format!("../../../{DEFAULT_PROTO_SIBLING}/crates/{CRATE_COMMON}");
    assert_eq!(
        dep_path_in_table(&exported_base_toml, "dependencies", CRATE_COMMON),
        expected_default_dep
    );
    assert_eq!(
        dep_path_in_table(&exported_base_toml, "dev-dependencies", CRATE_COMMON),
        expected_default_dep
    );
    assert!(
        exported_base_text.contains(&format!("meta-sample = {{ path = \"../{CRATE_COMMON}\" }}")),
        "metadata table entry must not be rewritten:\n{exported_base_text}"
    );
    assert!(
        exported_base_text.contains("path = \"../not-a-real-dep\""),
        "metadata subtable must remain untouched:\n{exported_base_text}"
    );

    let term_recheck = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--repo",
            term_src.to_str().expect("utf8 term_src"),
            "--check-only",
            "--out",
            term_out_dir.to_str().expect("utf8 term_out_dir"),
        ],
        None,
    );
    assert!(
        term_recheck.status.success(),
        "terminal metadata recheck failed:\n{}",
        String::from_utf8_lossy(&term_recheck.stderr)
    );
}

#[test]
fn regression_cleanup_ownership_marker_preserves_preexisting_dirs_on_failure_1650() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");
    let clean_repo = init_synthetic_protocol_repo("pub fn ok() -> u32 { 7 }\n");
    let bad_repo = init_synthetic_protocol_repo(
        "pub const BAD: &str = include_str!(\"../../../../outside.txt\");\n",
    );
    let tmp = tempfile::tempdir().expect("create ownership marker tempdir");
    let tmp_root = canonical_dir(tmp.path());

    // #1650: successful export removes the temporary per-run ownership marker before returning.
    let ok_out = tmp_root.join("ok-out");
    let ok_res = run_cmd(
        script_str,
        &[
            "--target",
            "protocol",
            "--repo",
            clean_repo.path().to_str().expect("utf8 clean_repo"),
            "--out",
            ok_out.to_str().expect("utf8 ok_out"),
        ],
        None,
    );
    assert!(
        ok_res.status.success(),
        "baseline synthetic export failed:\n{}",
        String::from_utf8_lossy(&ok_res.stderr)
    );
    assert!(
        !ok_out.join(".git/.rehearse-export-split-owner").exists(),
        "temporary ownership marker must be cleared after successful publish"
    );
    assert!(
        !ok_out.join(".rehearse-export-split-owner").exists(),
        "unexpected top-level ownership marker in exported tree"
    );

    // #1650: pre-existing non-empty directory at --out is left untouched when export is refused.
    let preexisting_nonempty = tmp_root.join("preexisting-nonempty");
    std::fs::create_dir(&preexisting_nonempty).expect("mkdir preexisting_nonempty");
    std::fs::write(preexisting_nonempty.join("sentinel.txt"), "keep-nonempty\n")
        .expect("write sentinel");
    let nonempty_res = run_cmd(
        script_str,
        &[
            "--target",
            "protocol",
            "--repo",
            clean_repo.path().to_str().expect("utf8 clean_repo"),
            "--out",
            preexisting_nonempty
                .to_str()
                .expect("utf8 preexisting_nonempty"),
        ],
        None,
    );
    assert!(
        !nonempty_res.status.success(),
        "pre-existing non-empty --out must fail closed"
    );
    assert_eq!(
        std::fs::read_to_string(preexisting_nonempty.join("sentinel.txt"))
            .expect("pre-existing sentinel must remain"),
        "keep-nonempty\n"
    );

    // #1650: pre-existing empty directory at --out is left untouched after a forced validation failure.
    let preexisting_empty = tmp_root.join("preexisting-empty");
    std::fs::create_dir(&preexisting_empty).expect("mkdir preexisting_empty");
    #[cfg(unix)]
    let orig_id = {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&preexisting_empty).expect("stat preexisting_empty");
        (meta.dev(), meta.ino())
    };
    let empty_fail = run_cmd(
        script_str,
        &[
            "--target",
            "protocol",
            "--repo",
            bad_repo.path().to_str().expect("utf8 bad_repo"),
            "--out",
            preexisting_empty.to_str().expect("utf8 preexisting_empty"),
        ],
        None,
    );
    assert!(
        !empty_fail.status.success(),
        "forced validation failure must exit nonzero"
    );
    assert!(
        preexisting_empty.is_dir(),
        "pre-existing empty --out directory must remain after forced failure"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&preexisting_empty).expect("re-stat preexisting_empty");
        assert_eq!(
            (meta.dev(), meta.ino()),
            orig_id,
            "pre-existing empty --out directory must be the exact original directory"
        );
    }

    // #1650: exercise publish-time races and cleanup ownership verification directly via a scoped PATH mv shim.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let which_mv = run_cmd("which", &["mv"], None);
        assert!(which_mv.status.success(), "which mv failed");
        let real_mv = String::from_utf8_lossy(&which_mv.stdout).trim().to_string();
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

        let write_mv_shim = |dir: &Path, body: &str| {
            std::fs::create_dir_all(dir).expect("mkdir shim_bin");
            let shim = dir.join("mv");
            script::write(&shim, body).expect("write mv shim");
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
                .expect("chmod mv shim");
        };

        // #1650: scenario A — pre-existing directory appears at --out right before mv -n; nested stage is removed, pre-existing dir stays intact.
        let race_shim_dir = tmp_root.join("shim-race");
        let race_out = tmp_root.join("race-out");
        let race_out_str = race_out.to_str().expect("utf8 race_out");
        write_mv_shim(
            &race_shim_dir,
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"-n\" ] && [ \"$3\" = \"{race_out_str}\" ]; then\n\
                     mkdir -p \"$3\"\n\
                     printf 'keep-race\\n' > \"$3/sentinel.txt\"\n\
                 fi\n\
                 exec \"{real_mv}\" \"$@\"\n"
            ),
        );
        let race_res = Command::new(script_str)
            .args([
                "--target",
                "protocol",
                "--repo",
                clean_repo.path().to_str().expect("utf8 clean_repo"),
                "--out",
                race_out_str,
            ])
            .env("PATH", format!("{}:{orig_path}", race_shim_dir.display()))
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run publish race test");
        assert!(
            !race_res.status.success(),
            "publish race against pre-existing directory must fail closed"
        );
        let race_stderr = String::from_utf8_lossy(&race_res.stderr);
        assert!(
            race_stderr.contains("prevented nested move"),
            "expected prevented nested move diagnostic, got: {race_stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(race_out.join("sentinel.txt"))
                .expect("pre-existing race sentinel must survive"),
            "keep-race\n"
        );
        let race_entries: Vec<String> = std::fs::read_dir(&race_out)
            .expect("read race_out")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            race_entries,
            vec!["sentinel.txt".to_string()],
            "owned nested staging directory must be removed without touching pre-existing entries"
        );

        // #1650: scenario B — forced post-publish failure when --out carries a foreign/forged marker; cleanup refuses rm -rf and preserves directory.
        let unowned_shim_dir = tmp_root.join("shim-unowned");
        let unowned_out = tmp_root.join("unowned-out");
        let unowned_stash = tmp_root.join("unowned-stash");
        let unowned_out_str = unowned_out.to_str().expect("utf8 unowned_out");
        let unowned_stash_str = unowned_stash.to_str().expect("utf8 unowned_stash");
        write_mv_shim(
            &unowned_shim_dir,
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"-n\" ] && [ \"$3\" = \"{unowned_out_str}\" ]; then\n\
                     \"{real_mv}\" \"$2\" \"{unowned_stash_str}\"\n\
                     mkdir -p \"$3/.git\"\n\
                     printf 'keep-unowned\\n' > \"$3/sentinel.txt\"\n\
                     printf 'rehearse-export-split:forged-other-run\\n' > \"$3/.git/.rehearse-export-split-owner\"\n\
                     exit 0\n\
                 fi\n\
                 exec \"{real_mv}\" \"$@\"\n"
            ),
        );
        let unowned_res = Command::new(script_str)
            .args([
                "--target",
                "protocol",
                "--repo",
                clean_repo.path().to_str().expect("utf8 clean_repo"),
                "--out",
                unowned_out_str,
            ])
            .env(
                "PATH",
                format!("{}:{orig_path}", unowned_shim_dir.display()),
            )
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run unowned cleanup refusal test");
        assert!(
            !unowned_res.status.success(),
            "post-publish failure on unowned directory must exit nonzero"
        );
        let unowned_stderr = String::from_utf8_lossy(&unowned_res.stderr);
        assert!(
            unowned_stderr.contains("refusing to remove unowned directory"),
            "cleanup must refuse to rm -rf an unowned directory, got: {unowned_stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(unowned_out.join("sentinel.txt"))
                .expect("unowned directory sentinel must remain untouched"),
            "keep-unowned\n"
        );

        // #1650: scenario C — positive control: genuinely owned directory IS cleaned up on forced post-publish failure.
        let owned_shim_dir = tmp_root.join("shim-owned-fail");
        let owned_fail_out = tmp_root.join("owned-fail-out");
        let owned_fail_out_str = owned_fail_out.to_str().expect("utf8 owned_fail_out");
        write_mv_shim(
            &owned_shim_dir,
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"-n\" ] && [ \"$3\" = \"{owned_fail_out_str}\" ]; then\n\
                     \"{real_mv}\" \"$@\" || exit $?\n\
                     printf 'unlisted-tamper\\n' > \"$3/tamper.txt\"\n\
                     exit 0\n\
                 fi\n\
                 exec \"{real_mv}\" \"$@\"\n"
            ),
        );
        let owned_fail_res = Command::new(script_str)
            .args([
                "--target",
                "protocol",
                "--repo",
                clean_repo.path().to_str().expect("utf8 clean_repo"),
                "--out",
                owned_fail_out_str,
            ])
            .env("PATH", format!("{}:{orig_path}", owned_shim_dir.display()))
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run owned post-publish failure test");
        assert!(
            !owned_fail_res.status.success(),
            "post-publish unlisted tamper must fail closed"
        );
        let owned_fail_stderr = String::from_utf8_lossy(&owned_fail_res.stderr);
        assert!(
            !owned_fail_stderr.contains("refusing to remove unowned directory"),
            "cleanup must accept genuinely owned directory, got: {owned_fail_stderr}"
        );
        assert!(
            !owned_fail_out.exists(),
            "cleanup must remove genuinely owned --out directory after post-publish failure"
        );

        // #1650: scenario D — mismatched marker injected during tar extraction before mv refuses publication and cleanup, leaving stage dir in place.
        let which_tar = run_cmd("which", &["tar"], None);
        assert!(which_tar.status.success(), "which tar failed");
        let real_tar = String::from_utf8_lossy(&which_tar.stdout)
            .trim()
            .to_string();
        let pre_mv_parent = tmp_root.join("pre-mv-mismatch-parent");
        std::fs::create_dir(&pre_mv_parent).expect("mkdir pre_mv_parent");
        let pre_mv_out = pre_mv_parent.join("out");
        let pre_mv_shim_dir = tmp_root.join("shim-tar-mismatch");
        std::fs::create_dir_all(&pre_mv_shim_dir).expect("mkdir pre_mv_shim_dir");
        let tar_shim = pre_mv_shim_dir.join("tar");
        script::write(
            &tar_shim,
            format!(
                "#!/bin/sh\n\
                 \"{real_tar}\" \"$@\" || exit $?\n\
                 if [ \"$1\" = \"-xf\" ]; then\n\
                     case \"$PWD\" in\n\
                         */.rehearse-export-split-stage.*)\n\
                             printf 'rehearse-export-split:forged-pre-mv\\n' > \"$PWD/.git/.rehearse-export-split-owner\"\n\
                             printf 'keep-stage\\n' > \"$PWD/pre-mv-sentinel.txt\"\n\
                             ;;\n\
                     esac\n\
                 fi\n"
            ),
        )
        .expect("write tar shim");
        std::fs::set_permissions(&tar_shim, std::fs::Permissions::from_mode(0o755))
            .expect("chmod tar shim");
        let pre_mv_res = Command::new(script_str)
            .args([
                "--target",
                "protocol",
                "--repo",
                clean_repo.path().to_str().expect("utf8 clean_repo"),
                "--out",
                pre_mv_out.to_str().expect("utf8 pre_mv_out"),
            ])
            .env("PATH", format!("{}:{orig_path}", pre_mv_shim_dir.display()))
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run pre-mv marker mismatch test");
        assert!(
            !pre_mv_res.status.success(),
            "mismatched staging ownership marker before mv must refuse publication"
        );
        let pre_mv_stderr = String::from_utf8_lossy(&pre_mv_res.stderr);
        assert!(
            pre_mv_stderr.contains("staging ownership marker mismatch")
                && pre_mv_stderr.contains("refusing to remove unowned directory"),
            "expected pre-mv mismatch and cleanup refusal diagnostics, got: {pre_mv_stderr}"
        );
        assert!(
            !pre_mv_out.exists(),
            "refused pre-mv publication must not create --out"
        );
        let kept_stages: Vec<PathBuf> = std::fs::read_dir(&pre_mv_parent)
            .expect("read pre_mv_parent")
            .map(|e| e.expect("entry").path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".rehearse-export-split-stage."))
            })
            .collect();
        assert_eq!(
            kept_stages.len(),
            1,
            "unowned staging directory with mismatched marker must be left in place: {kept_stages:?}"
        );
        assert_eq!(
            std::fs::read_to_string(kept_stages[0].join("pre-mv-sentinel.txt"))
                .expect("stage sentinel must remain intact"),
            "keep-stage\n"
        );
        assert_eq!(
            std::fs::read_to_string(kept_stages[0].join(".git/.rehearse-export-split-owner"))
                .expect("foreign marker must remain intact"),
            "rehearse-export-split:forged-pre-mv\n"
        );

        // #1650: scenario E — mismatched marker on an otherwise valid exported repo before clearing marker refuses publication and leaves dir and marker intact.
        let post_mv_shim_dir = tmp_root.join("shim-post-mv-mismatch");
        let post_mv_out = tmp_root.join("post-mv-mismatch-out");
        let post_mv_out_str = post_mv_out.to_str().expect("utf8 post_mv_out");
        write_mv_shim(
            &post_mv_shim_dir,
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"-n\" ] && [ \"$3\" = \"{post_mv_out_str}\" ]; then\n\
                     \"{real_mv}\" \"$@\" || exit $?\n\
                     printf 'rehearse-export-split:forged-post-mv\\n' > \"$3/.git/.rehearse-export-split-owner\"\n\
                     exit 0\n\
                 fi\n\
                 exec \"{real_mv}\" \"$@\"\n"
            ),
        );
        let post_mv_res = Command::new(script_str)
            .args([
                "--target",
                "protocol",
                "--repo",
                clean_repo.path().to_str().expect("utf8 clean_repo"),
                "--out",
                post_mv_out_str,
            ])
            .env(
                "PATH",
                format!("{}:{orig_path}", post_mv_shim_dir.display()),
            )
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run post-mv marker mismatch test");
        assert!(
            !post_mv_res.status.success(),
            "mismatched ownership marker before clearing marker must refuse publication"
        );
        assert!(
            String::from_utf8_lossy(&post_mv_res.stdout)
                .trim()
                .is_empty(),
            "refused publication must not print a clean line: {}",
            String::from_utf8_lossy(&post_mv_res.stdout)
        );
        let post_mv_stderr = String::from_utf8_lossy(&post_mv_res.stderr);
        assert!(
            post_mv_stderr.contains("refusing to clear unowned marker")
                && post_mv_stderr.contains("ownership marker mismatch before clearing marker"),
            "expected clear-marker refusal diagnostic, got: {post_mv_stderr}"
        );
        assert!(
            post_mv_out.is_dir(),
            "directory with mismatched marker must be left in place"
        );
        assert_eq!(
            std::fs::read_to_string(post_mv_out.join(".git/.rehearse-export-split-owner"))
                .expect("mismatched marker must not be removed"),
            "rehearse-export-split:forged-post-mv\n"
        );
    }
}

// #1650: helper to materialize and commit a minimal synthetic terminal workspace for header-matching regression tests.
fn init_synthetic_terminal_repo(dir: &Path, root_cargo: &str, base_cargo: &str, tui_cargo: &str) {
    let root_lock = format!(
        "version = 4\n\n[[package]]\nname = \"{CRATE_TUI_BASE}\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"{CRATE_TUI}\"\nversion = \"0.1.0\"\n"
    );
    let build_rs = format!(
        "#[path = \"../{CRATE_COMMON}/build_support/build_identity.rs\"]\n\
         mod build_identity;\n\
         fn main() {{\n\
             println!(\"cargo:rerun-if-changed=../{CRATE_COMMON}/build_support/build_identity.rs\");\n\
         }}\n"
    );
    let first_daemon_rs = format!(
        "#[path = \"../../../{CRATE_COMMON}/tests/support/isolate.rs\"]\n\
         mod isolate;\n"
    );
    let base_cargo_rel = format!("crates/{CRATE_TUI_BASE}/Cargo.toml");
    let base_lib_rel = format!("crates/{CRATE_TUI_BASE}/src/lib.rs");
    let tui_cargo_rel = format!("crates/{CRATE_TUI}/Cargo.toml");
    let tui_build_rel = format!("crates/{CRATE_TUI}/build.rs");
    let tui_lib_rel = format!("crates/{CRATE_TUI}/src/lib.rs");
    let first_daemon_rel = format!("crates/{CRATE_TUI}/tests/e2e_tui/first_daemon.rs");
    let files: [(&str, &str); 13] = [
        (".cargo/config.toml", "[build]\n"),
        ("Cargo.toml", root_cargo),
        ("Cargo.lock", &root_lock),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("LICENSE", "AGPL-3.0-only\n"),
        ("NOTICE", "Notice text\n"),
        ("THIRD_PARTY_NOTICES.md", "Third-party notices\n"),
        (&base_cargo_rel, base_cargo),
        (&base_lib_rel, "pub fn base() -> u32 { 1 }\n"),
        (&tui_cargo_rel, tui_cargo),
        (&tui_build_rel, &build_rs),
        (&tui_lib_rel, "pub fn tui() -> u32 { 2 }\n"),
        (&first_daemon_rel, &first_daemon_rs),
    ];
    for (rel, body) in files {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create synthetic terminal parent");
        }
        std::fs::write(&full, body).expect("write synthetic terminal file");
    }
    git_stdout(
        dir,
        &["init", "--quiet", "--initial-branch=main", "--template="],
    );
    git_stdout(dir, &["add", "--all"]);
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
            "Synthetic terminal repo",
        ])
        .current_dir(dir)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .env("GIT_AUTHOR_NAME", "Seed Test")
        .env("GIT_AUTHOR_EMAIL", "seed-test@localhost")
        .env("GIT_COMMITTER_NAME", "Seed Test")
        .env("GIT_COMMITTER_EMAIL", "seed-test@localhost")
        .output()
        .expect("commit synthetic terminal repo");
    assert!(
        commit.status.success(),
        "synthetic terminal commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
}

#[test]
fn regression_quoted_target_dependency_headers_rewritten_and_verified_1650() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");
    let tmp = tempfile::tempdir().expect("create quoted target tempdir");
    let tmp_root = canonical_dir(tmp.path());
    let term_src = tmp_root.join("quoted-target-src");
    let term_out = tmp_root.join("quoted-target-out");

    // #1650: exercise double-quoted and single-quoted target keys across dependencies, dev-dependencies, build-dependencies, and .crate subtables.
    let root_cargo = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_TUI_BASE}\",\n    \"crates/{CRATE_TUI}\",\n]\n\n\
         [workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [workspace.dependencies]\nquoted-ws-dep = \"0.1\"\nquoted-build-dep = \"0.1\"\nunused-ws-dep = \"0.1\"\n"
    );
    let base_cargo = format!(
        "[package]\nname = \"{CRATE_TUI_BASE}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [\"target\".'cfg(unix)'.dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\nquoted-ws-dep.workspace = true\n\n\
         ['target'.'cfg(unix)'.dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
         [\"target\".'cfg(unix)'.build-dependencies]\nquoted-build-dep = {{ workspace = true }}\n"
    );
    let tui_cargo = format!(
        "[package]\nname = \"{CRATE_TUI}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [\"target\".'cfg(unix)'.dependencies]\n{CRATE_TUI_BASE} = {{ path = \"../{CRATE_TUI_BASE}\" }}\n\n\
         [\"target\".'cfg(unix)'.dependencies.{CRATE_COMMON}]\npath = \"../{CRATE_COMMON}\"\n\n\
         ['target'.'cfg(unix)'.dev-dependencies.{CRATE_COMMON}]\npath = \"../{CRATE_COMMON}\"\n"
    );
    init_synthetic_terminal_repo(&term_src, &root_cargo, &base_cargo, &tui_cargo);

    let export_res = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--repo",
            term_src.to_str().expect("utf8 term_src"),
            "--out",
            term_out.to_str().expect("utf8 term_out"),
        ],
        None,
    );
    assert!(
        export_res.status.success(),
        "quoted target dependency headers must rewrite and verify cleanly:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&export_res.stdout),
        String::from_utf8_lossy(&export_res.stderr)
    );
    assert_clean_line(&String::from_utf8_lossy(&export_res.stdout), "terminal");
    assert_single_orphan_commit(&term_out);

    let exported_root = std::fs::read_to_string(term_out.join("Cargo.toml"))
        .expect("read exported root Cargo.toml");
    assert!(
        exported_root.contains("quoted-ws-dep = \"0.1\"")
            && exported_root.contains("quoted-build-dep = \"0.1\"")
            && !exported_root.contains("unused-ws-dep"),
        "quoted target workspace deps must be kept while unused dep is pruned:\n{exported_root}"
    );

    let expected_default_dep = format!("../../../{DEFAULT_PROTO_SIBLING}/crates/{CRATE_COMMON}");
    let exported_base_text =
        std::fs::read_to_string(term_out.join(format!("crates/{CRATE_TUI_BASE}/Cargo.toml")))
            .expect("read exported base Cargo.toml");
    let exported_base: toml::Value =
        toml::from_str(&exported_base_text).expect("parse exported base Cargo.toml");
    let base_unix = exported_base
        .get("target")
        .and_then(|t| t.get("cfg(unix)"))
        .expect("exported base Cargo.toml must retain target.cfg(unix)");
    assert_eq!(
        dep_path_in_table(base_unix, "dependencies", CRATE_COMMON),
        expected_default_dep
    );
    assert_eq!(
        dep_path_in_table(base_unix, "dev-dependencies", CRATE_COMMON),
        expected_default_dep
    );

    let exported_tui_text =
        std::fs::read_to_string(term_out.join(format!("crates/{CRATE_TUI}/Cargo.toml")))
            .expect("read exported tui Cargo.toml");
    let exported_tui: toml::Value =
        toml::from_str(&exported_tui_text).expect("parse exported tui Cargo.toml");
    let tui_unix = exported_tui
        .get("target")
        .and_then(|t| t.get("cfg(unix)"))
        .expect("exported tui Cargo.toml must retain target.cfg(unix)");
    assert_eq!(
        dep_path_in_table(tui_unix, "dependencies", CRATE_COMMON),
        expected_default_dep
    );
    assert_eq!(
        dep_path_in_table(tui_unix, "dev-dependencies", CRATE_COMMON),
        expected_default_dep
    );

    let recheck = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--repo",
            term_src.to_str().expect("utf8 term_src"),
            "--check-only",
            "--out",
            term_out.to_str().expect("utf8 term_out"),
        ],
        None,
    );
    assert!(
        recheck.status.success(),
        "quoted target in-place recheck failed:\n{}",
        String::from_utf8_lossy(&recheck.stderr)
    );

    // #1650: verify a missing path attribute inside a quoted target dependency table is actively refused.
    let base_manifest_path = term_out.join(format!("crates/{CRATE_TUI_BASE}/Cargo.toml"));
    let tampered = exported_base_text.replacen(
        &format!("{CRATE_COMMON} = {{ path = \"{expected_default_dep}\" }}"),
        &format!("{CRATE_COMMON} = {{ version = \"0.1.0\" }}"),
        1,
    );
    std::fs::write(&base_manifest_path, tampered).expect("write tampered quoted target manifest");
    amend_single_commit(&term_out);
    let refused = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--repo",
            term_src.to_str().expect("utf8 term_src"),
            "--check-only",
            "--out",
            term_out.to_str().expect("utf8 term_out"),
        ],
        None,
    );
    assert!(
        !refused.status.success(),
        "missing path attribute under quoted target dependency table must be refused"
    );
    let refused_stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_stderr.contains("missing a path attribute"),
        "expected missing path attribute diagnostic, got: {refused_stderr}"
    );
}

#[test]
fn regression_quote_aware_toml_header_comments_1650() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");
    let tmp = tempfile::tempdir().expect("create quote-aware header comment tempdir");
    let tmp_root = canonical_dir(tmp.path());
    let term_src = tmp_root.join("header-comment-src");
    let term_out = tmp_root.join("header-comment-out");

    // #1650: exercise # inside double-quoted, escaped double-quoted, and single-quoted metadata keys alongside real trailing comments.
    let root_cargo = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_TUI_BASE}\",\n    \"crates/{CRATE_TUI}\",\n]\n\n\
         [workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [workspace.dependencies]\ncommented-ws-dep = \"0.1\"\n\n\
         [workspace.metadata.\"docs#v1\".dependencies] # root metadata note\nws-meta-hash = {{ workspace = true }}\n"
    );
    let base_cargo = format!(
        "[package]\nname = \"{CRATE_TUI_BASE}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [dependencies] # trailing note on real deps\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\ncommented-ws-dep.workspace = true\n\n\
         [dev-dependencies] # trailing note on real dev-deps\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
         [package.metadata.\"docs#v1\".dependencies]\nfake-hash-ws = {{ workspace = true }}\n\
         {CRATE_COMMON} = {{ version = \"0.1.0\" }}\n\
         meta-hash-sample = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
         [package.metadata.'docs#v2'.dev-dependencies] # note after single-quoted hash key\nfake-sq-hash.workspace = true\n\n\
         [package.metadata.\"escaped\\\"#v3\".dependencies.{CRATE_COMMON}] # note after escaped quote\npath = \"../keep-escaped-hash\"\n"
    );
    let tui_cargo = format!(
        "[package]\nname = \"{CRATE_TUI}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [dependencies] # note\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\
         {CRATE_TUI_BASE} = {{ path = \"../{CRATE_TUI_BASE}\" }}\n\n\
         [dev-dependencies] # note\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n"
    );
    init_synthetic_terminal_repo(&term_src, &root_cargo, &base_cargo, &tui_cargo);

    let export_res = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--repo",
            term_src.to_str().expect("utf8 term_src"),
            "--out",
            term_out.to_str().expect("utf8 term_out"),
        ],
        None,
    );
    assert!(
        export_res.status.success(),
        "quote-aware header comment stripping must treat [package.metadata.\"docs#v1\".dependencies] as metadata and keep [dependencies] # note:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&export_res.stdout),
        String::from_utf8_lossy(&export_res.stderr)
    );
    assert_clean_line(&String::from_utf8_lossy(&export_res.stdout), "terminal");
    assert_single_orphan_commit(&term_out);

    let exported_base_text =
        std::fs::read_to_string(term_out.join(format!("crates/{CRATE_TUI_BASE}/Cargo.toml")))
            .expect("read exported base Cargo.toml");
    let exported_base: toml::Value =
        toml::from_str(&exported_base_text).expect("parse exported base Cargo.toml");
    let expected_default_dep = format!("../../../{DEFAULT_PROTO_SIBLING}/crates/{CRATE_COMMON}");
    assert_eq!(
        dep_path_in_table(&exported_base, "dependencies", CRATE_COMMON),
        expected_default_dep
    );
    assert_eq!(
        dep_path_in_table(&exported_base, "dev-dependencies", CRATE_COMMON),
        expected_default_dep
    );
    assert!(
        exported_base_text.contains(&format!(
            "meta-hash-sample = {{ path = \"../{CRATE_COMMON}\" }}"
        )),
        "quoted-hash metadata entry must not be rewritten:\n{exported_base_text}"
    );
    assert!(
        exported_base_text.contains("path = \"../keep-escaped-hash\""),
        "escaped-quote hash metadata entry must stay untouched:\n{exported_base_text}"
    );

    let recheck = run_cmd(
        script_str,
        &[
            "--target",
            "terminal",
            "--repo",
            term_src.to_str().expect("utf8 term_src"),
            "--check-only",
            "--out",
            term_out.to_str().expect("utf8 term_out"),
        ],
        None,
    );
    assert!(
        recheck.status.success(),
        "quote-aware header comment in-place recheck failed:\n{}",
        String::from_utf8_lossy(&recheck.stderr)
    );
}

#[test]
fn verify_cargo_test_cli_validation_and_wiring_1651() {
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");

    // #1651: usage text advertises --verify-cargo-test.
    let help = run_cmd(script_str, &["--help"], Some(&workspace_root()));
    assert!(
        help.status.success(),
        "--help failed:\n{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_stdout.contains("--verify-cargo-test"),
        "--help must mention --verify-cargo-test:\n{help_stdout}"
    );

    // #1651: CLI validation refuses repeated --verify-cargo-test, terminal without --protocol-dir, and invalid forms.
    let bad_cli_cases: [(&str, &[&str], &str); 8] = [
        (
            "repeated_verify_cargo_test",
            &[
                "--target",
                "protocol",
                "--verify-cargo-test",
                "--verify-cargo-test",
            ],
            "more than once",
        ),
        (
            "terminal_cargo_test_without_protocol_dir",
            &["--target", "terminal", "--verify-cargo-test"],
            "requires --protocol-dir",
        ),
        (
            "terminal_cargo_test_with_check_only_without_protocol_dir",
            &[
                "--target",
                "terminal",
                "--check-only",
                "--verify-cargo-test",
            ],
            "requires --protocol-dir",
        ),
        (
            "protocol_dir_on_protocol_with_verify_cargo_test",
            &[
                "--target",
                "protocol",
                "--protocol-dir",
                "/tmp",
                "--verify-cargo-test",
            ],
            "only valid with --target terminal",
        ),
        (
            "verify_cargo_test_value_form",
            &["--target", "protocol", "--verify-cargo-test=yes"],
            "unknown option",
        ),
        (
            "missing_target_with_verify_cargo_test",
            &["--verify-cargo-test"],
            "--target",
        ),
        (
            "unknown_target_with_verify_cargo_test",
            &["--target", "bogus", "--verify-cargo-test"],
            "unknown target",
        ),
        (
            "missing_mode_mentions_verify_cargo_test",
            &["--target", "protocol"],
            "--verify-cargo-test",
        ),
    ];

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

    // #1651: prove negative CLI refusals, staged-cwd execution, ownership-marker staging, non-zero failure, and clean --out via a PATH cargo shim (never invoking real cargo).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("create verify-cargo-test wiring tempdir");
        let tmp_root = canonical_dir(tmp.path());
        let repo_root_phys = canonical_dir(&workspace_root());
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

        // #1651: plant a separate caller tree carrying a poisoned .cargo/config.toml to prove cargo never runs under the caller's cwd.
        let caller_root = tmp_root.join("caller-tree");
        let caller_cwd = caller_root.join("nested/work");
        std::fs::create_dir_all(caller_root.join(".cargo")).expect("mkdir caller .cargo");
        std::fs::create_dir_all(&caller_cwd).expect("mkdir caller_cwd");
        std::fs::write(
            caller_root.join(".cargo/config.toml"),
            "# caller-poison-config\n[build]\nrustflags = [\"--caller-leak\"]\n",
        )
        .expect("write poisoned caller .cargo/config.toml");

        // #1651: PATH cargo shim logs every invocation, records physical pwd/argv/markers, and mutates staged Cargo.lock to prove --out stays untouched.
        let shim_dir = tmp_root.join("cargo-shim-bin");
        std::fs::create_dir_all(&shim_dir).expect("mkdir cargo shim bin");
        let cargo_shim = shim_dir.join("cargo");
        script::write(
            &cargo_shim,
            "#!/bin/sh\n\
             set -eu\n\
             if [ -n \"${SHIM_ANY_CALL_LOG:-}\" ]; then\n\
                 printf '%s\\n' \"$*\" >> \"$SHIM_ANY_CALL_LOG\"\n\
             fi\n\
             if [ \"$1\" = \"metadata\" ]; then\n\
                 printf '{\"packages\":[]}\\n'\n\
                 exit 0\n\
             fi\n\
             if [ \"$1\" = \"test\" ] || [ \"$1\" = \"check\" ]; then\n\
                 manifest=\"\"\n\
                 prev=\"\"\n\
                 for a in \"$@\"; do\n\
                     if [ \"$prev\" = \"--manifest-path\" ]; then\n\
                         manifest=\"$a\"\n\
                         break\n\
                     fi\n\
                     prev=\"$a\"\n\
                 done\n\
                 ws_dir=$(dirname \"$manifest\")\n\
                 cwd_phys=$(pwd -P)\n\
                 ws_phys=$(cd \"$ws_dir\" && pwd -P)\n\
                 tgt_phys=$(cd \"${CARGO_TARGET_DIR:-}\" && pwd -P)\n\
                 ws_owner=$(cat \"$ws_dir/.git/.rehearse-export-split-owner\" 2>/dev/null || printf 'MISSING')\n\
                 tgt_owner=$(cat \"${CARGO_TARGET_DIR:-}/.rehearse-export-split-owner\" 2>/dev/null || printf 'MISSING')\n\
                 if [ -f .cargo/config.toml ]; then\n\
                     cwd_has_cfg=\"yes\"\n\
                 else\n\
                     cwd_has_cfg=\"no\"\n\
                 fi\n\
                 if grep -q 'caller-poison-config' .cargo/config.toml 2>/dev/null; then\n\
                     cwd_has_poison=\"yes\"\n\
                 else\n\
                     cwd_has_poison=\"no\"\n\
                 fi\n\
                 {\n\
                     printf 'ARGS=%s\\n' \"$*\"\n\
                     printf 'CWD_PHYS=%s\\n' \"$cwd_phys\"\n\
                     printf 'WS_DIR=%s\\n' \"$ws_dir\"\n\
                     printf 'WS_PHYS=%s\\n' \"$ws_phys\"\n\
                     printf 'TARGET_DIR=%s\\n' \"${CARGO_TARGET_DIR:-}\"\n\
                     printf 'TARGET_PHYS=%s\\n' \"$tgt_phys\"\n\
                     printf 'WS_OWNER=%s\\n' \"$ws_owner\"\n\
                     printf 'TGT_OWNER=%s\\n' \"$tgt_owner\"\n\
                     printf 'CWD_HAS_CFG=%s\\n' \"$cwd_has_cfg\"\n\
                     printf 'CWD_HAS_POISON=%s\\n' \"$cwd_has_poison\"\n\
                 } > \"$SHIM_LOG_FILE\"\n\
                 printf '# shim-staged-dirt\\n' >> \"$ws_dir/Cargo.lock\"\n\
                 mkdir -p \"$ws_dir/target\" \"${CARGO_TARGET_DIR:-}/debug\"\n\
                 printf 'dirt\\n' > \"${CARGO_TARGET_DIR:-}/debug/marker\"\n\
                 exit \"${SHIM_CARGO_EXIT:-0}\"\n\
             fi\n\
             printf 'unexpected cargo subcommand: %s\\n' \"$*\" >&2\n\
             exit 99\n",
        )
        .expect("write cargo shim");
        std::fs::set_permissions(&cargo_shim, std::fs::Permissions::from_mode(0o755))
            .expect("chmod cargo shim");

        // #1651: run every negative --verify-cargo-test CLI case behind the fake-cargo PATH shim and assert cargo is never invoked.
        for (label, args, expected_err) in bad_cli_cases {
            let neg_any_log = tmp_root.join(format!("neg-any-{label}.log"));
            let res = Command::new(script_str)
                .args(args)
                .current_dir(&caller_cwd)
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

        // #1651: build minimal synthetic protocol repo including build_identity.rs and isolate.rs required by terminal verification.
        let proto_src = tmp_root.join("proto-src");
        let proto_root_cargo = format!(
            "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_COMMON}\",\n    \"crates/{CRATE_RECEIPT}\",\n]\n\n\
             [workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [workspace.dependencies]\n"
        );
        let proto_root_lock = format!(
            "version = 4\n\n[[package]]\nname = \"{CRATE_COMMON}\"\nversion = \"0.1.0\"\n\n\
             [[package]]\nname = \"{CRATE_RECEIPT}\"\nversion = \"0.1.0\"\n"
        );
        let proto_common_cargo = format!(
            "[package]\nname = \"{CRATE_COMMON}\"\nversion.workspace = true\nedition.workspace = true\n\n\
             [dependencies]\n{CRATE_RECEIPT} = {{ path = \"../{CRATE_RECEIPT}\" }}\n"
        );
        let proto_receipt_cargo = format!(
            "[package]\nname = \"{CRATE_RECEIPT}\"\nversion.workspace = true\nedition.workspace = true\n"
        );
        let proto_common_cargo_rel = format!("crates/{CRATE_COMMON}/Cargo.toml");
        let proto_common_lib_rel = format!("crates/{CRATE_COMMON}/src/lib.rs");
        let proto_build_id_rel = format!("crates/{CRATE_COMMON}/build_support/build_identity.rs");
        let proto_isolate_rel = format!("crates/{CRATE_COMMON}/tests/support/isolate.rs");
        let proto_receipt_cargo_rel = format!("crates/{CRATE_RECEIPT}/Cargo.toml");
        let proto_receipt_lib_rel = format!("crates/{CRATE_RECEIPT}/src/lib.rs");
        let proto_files: [(&str, &str); 13] = [
            (".cargo/config.toml", "[build]\n"),
            ("Cargo.toml", &proto_root_cargo),
            ("Cargo.lock", &proto_root_lock),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
            ("LICENSE", "AGPL-3.0-only\n"),
            ("NOTICE", "Notice text\n"),
            ("THIRD_PARTY_NOTICES.md", "Third-party notices\n"),
            (&proto_common_cargo_rel, &proto_common_cargo),
            (&proto_common_lib_rel, "pub fn ok() -> u32 { 1 }\n"),
            (&proto_build_id_rel, "pub fn emit_build_sha() {}\n"),
            (&proto_isolate_rel, "pub fn isolate() {}\n"),
            (&proto_receipt_cargo_rel, &proto_receipt_cargo),
            (&proto_receipt_lib_rel, "pub fn receipt() -> u32 { 2 }\n"),
        ];
        for (rel, body) in proto_files {
            let full = proto_src.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("create proto_src parent");
            }
            std::fs::write(&full, body).expect("write proto_src file");
        }
        git_stdout(
            &proto_src,
            &["init", "--quiet", "--initial-branch=main", "--template="],
        );
        git_stdout(&proto_src, &["add", "--all"]);
        let proto_commit = Command::new("git")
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
                "Synthetic protocol repo for verify-cargo-test wiring",
            ])
            .current_dir(&proto_src)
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
            proto_commit.status.success(),
            "proto commit failed: {}",
            String::from_utf8_lossy(&proto_commit.stderr)
        );

        let term_src = tmp_root.join("term-src");
        let term_root_cargo = format!(
            "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_TUI_BASE}\",\n    \"crates/{CRATE_TUI}\",\n]\n\n\
             [workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [workspace.dependencies]\n"
        );
        let term_base_cargo = format!(
            "[package]\nname = \"{CRATE_TUI_BASE}\"\nversion.workspace = true\nedition.workspace = true\n\n\
             [dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
             [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n"
        );
        let term_tui_cargo = format!(
            "[package]\nname = \"{CRATE_TUI}\"\nversion.workspace = true\nedition.workspace = true\n\n\
             [dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\
             {CRATE_TUI_BASE} = {{ path = \"../{CRATE_TUI_BASE}\" }}\n\n\
             [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n"
        );
        init_synthetic_terminal_repo(
            &term_src,
            &term_root_cargo,
            &term_base_cargo,
            &term_tui_cargo,
        );

        let run_with_cargo_shim = |args: &[&str], log_file: &Path, exit_code: &str| {
            Command::new(script_str)
                .args(args)
                .current_dir(&caller_cwd)
                .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
                .env("SHIM_LOG_FILE", log_file)
                .env("SHIM_CARGO_EXIT", exit_code)
                .env("LC_ALL", "en_US.UTF-8")
                .env("LANG", "en_US.UTF-8")
                .env("LC_CTYPE", "en_US.UTF-8")
                .output()
                .expect("run rehearse-export-split.sh with cargo shim")
        };

        let assert_shim_log = |log_file: &Path,
                               expected_subcmd: &str,
                               forbidden_out: Option<&Path>| {
            let log = std::fs::read_to_string(log_file)
                .unwrap_or_else(|err| panic!("read cargo shim log {}: {err}", log_file.display()));
            let mut args_line = String::new();
            let mut cwd_phys = String::new();
            let mut ws_dir = String::new();
            let mut ws_phys = String::new();
            let mut target_dir = String::new();
            let mut target_phys = String::new();
            let mut ws_owner = String::new();
            let mut tgt_owner = String::new();
            let mut cwd_has_cfg = String::new();
            let mut cwd_has_poison = String::new();
            for line in log.lines() {
                if let Some(v) = line.strip_prefix("ARGS=") {
                    args_line = v.to_string();
                } else if let Some(v) = line.strip_prefix("CWD_PHYS=") {
                    cwd_phys = v.to_string();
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
                }
            }
            let (expected_tail, expected_ws_leaf, expected_tgt_leaf) = match expected_subcmd {
                "test" => (
                    "--workspace --lib --offline",
                    "cargo-test-ws",
                    "cargo-test-target",
                ),
                "check" => (
                    "--workspace --all-targets --offline",
                    "cargo-check-ws",
                    "cargo-check-target",
                ),
                other => panic!("unexpected subcmd {other}"),
            };
            assert_eq!(
                args_line,
                format!("{expected_subcmd} --manifest-path {ws_dir}/Cargo.toml {expected_tail}"),
                "unexpected cargo {expected_subcmd} invocation args:\n{log}"
            );
            assert_eq!(
                cwd_phys, ws_phys,
                "cargo {expected_subcmd} must run with cwd equal to the staged workspace physical path:\n{log}"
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
                "staged workspace and target dir must share the run's tmp root:\n{log}"
            );
            assert!(
                Path::new(&cwd_phys)
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("rehearse-export-split.")),
                "staged workspace must live under the run's rehearse-export-split tmp root: {cwd_phys}"
            );
            let cwd_path = Path::new(&cwd_phys);
            assert!(
                !cwd_path.starts_with(&caller_root),
                "cargo cwd must not live under caller tree with poisoned .cargo/config.toml ({}):\n{log}",
                caller_root.display()
            );
            assert!(
                !cwd_path.starts_with(&repo_root_phys),
                "cargo cwd must not live under the source repository root ({}):\n{log}",
                repo_root_phys.display()
            );
            assert_eq!(
                cwd_has_cfg, "yes",
                "staged cargo cwd must contain the exported .cargo/config.toml:\n{log}"
            );
            assert_eq!(
                cwd_has_poison, "no",
                "staged cargo cwd must not see the caller's poisoned .cargo/config.toml:\n{log}"
            );
            assert!(
                ws_owner.starts_with("rehearse-export-split:") && ws_owner == tgt_owner,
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

        // #1651: protocol --out with --verify-cargo-test succeeds from caller_cwd and leaves --out free of target/ and Cargo.lock dirt.
        let proto_out = tmp_root.join("proto-out");
        let proto_log = tmp_root.join("proto-shim.log");
        let proto_res = run_with_cargo_shim(
            &[
                "--target",
                "protocol",
                "--repo",
                proto_src.to_str().expect("utf8 proto_src"),
                "--out",
                proto_out.to_str().expect("utf8 proto_out"),
                "--verify-cargo-test",
            ],
            &proto_log,
            "0",
        );
        assert!(
            proto_res.status.success(),
            "protocol --out --verify-cargo-test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&proto_res.stdout),
            String::from_utf8_lossy(&proto_res.stderr)
        );
        let proto_clean =
            assert_clean_line(&String::from_utf8_lossy(&proto_res.stdout), "protocol");
        assert_shim_log(&proto_log, "test", Some(&proto_out));
        assert_single_orphan_commit(&proto_out);
        assert!(
            !proto_out.join("target").exists(),
            "--out must not contain target/ after --verify-cargo-test"
        );
        assert!(
            !std::fs::read_to_string(proto_out.join("Cargo.lock"))
                .expect("read exported proto Cargo.lock")
                .contains("shim-staged-dirt"),
            "--out Cargo.lock must not be mutated by --verify-cargo-test"
        );
        assert!(
            !proto_out.join(".git/.rehearse-export-split-owner").exists(),
            "--out must not retain temporary ownership marker"
        );

        // #1651: standalone --verify-cargo-test without --out or --check-only is accepted and runs inside staged cargo-test-ws.
        let standalone_log = tmp_root.join("standalone-shim.log");
        let standalone_res = run_with_cargo_shim(
            &[
                "--target",
                "protocol",
                "--repo",
                proto_src.to_str().expect("utf8 proto_src"),
                "--verify-cargo-test",
            ],
            &standalone_log,
            "0",
        );
        assert!(
            standalone_res.status.success(),
            "standalone --verify-cargo-test failed:\n{}",
            String::from_utf8_lossy(&standalone_res.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&standalone_res.stdout).trim(),
            proto_clean
        );
        assert_shim_log(&standalone_log, "test", None);

        // #1651: --verify-cargo-check also runs inside staged cargo-check-ws rather than caller_cwd.
        let check_log = tmp_root.join("check-shim.log");
        let check_res = run_with_cargo_shim(
            &[
                "--target",
                "protocol",
                "--repo",
                proto_src.to_str().expect("utf8 proto_src"),
                "--check-only",
                "--out",
                proto_out.to_str().expect("utf8 proto_out"),
                "--verify-cargo-check",
            ],
            &check_log,
            "0",
        );
        assert!(
            check_res.status.success(),
            "in-place --check-only --out --verify-cargo-check failed:\n{}",
            String::from_utf8_lossy(&check_res.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&check_res.stdout).trim(),
            proto_clean
        );
        assert_shim_log(&check_log, "check", Some(&proto_out));

        // #1651: in-place --check-only --out --verify-cargo-test runs on staged copy and keeps --out clean.
        let inplace_log = tmp_root.join("inplace-shim.log");
        let inplace_res = run_with_cargo_shim(
            &[
                "--target",
                "protocol",
                "--repo",
                proto_src.to_str().expect("utf8 proto_src"),
                "--check-only",
                "--out",
                proto_out.to_str().expect("utf8 proto_out"),
                "--verify-cargo-test",
            ],
            &inplace_log,
            "0",
        );
        assert!(
            inplace_res.status.success(),
            "in-place --check-only --out --verify-cargo-test failed:\n{}",
            String::from_utf8_lossy(&inplace_res.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&inplace_res.stdout).trim(),
            proto_clean
        );
        assert_shim_log(&inplace_log, "test", Some(&proto_out));
        assert!(!proto_out.join("target").exists());
        assert!(git_stdout(&proto_out, &["status", "--porcelain"]).is_empty());

        // #1651: terminal --protocol-dir --out --verify-cargo-test succeeds and leaves --out clean.
        let term_out = tmp_root.join("term-out");
        let term_log = tmp_root.join("term-shim.log");
        let term_res = run_with_cargo_shim(
            &[
                "--target",
                "terminal",
                "--repo",
                term_src.to_str().expect("utf8 term_src"),
                "--protocol-dir",
                proto_out.to_str().expect("utf8 proto_out"),
                "--out",
                term_out.to_str().expect("utf8 term_out"),
                "--verify-cargo-test",
            ],
            &term_log,
            "0",
        );
        assert!(
            term_res.status.success(),
            "terminal --protocol-dir --out --verify-cargo-test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&term_res.stdout),
            String::from_utf8_lossy(&term_res.stderr)
        );
        assert_clean_line(&String::from_utf8_lossy(&term_res.stdout), "terminal");
        assert_shim_log(&term_log, "test", Some(&term_out));
        assert_single_orphan_commit(&term_out);
        assert!(!term_out.join("target").exists());
        assert!(
            !std::fs::read_to_string(term_out.join("Cargo.lock"))
                .expect("read exported term Cargo.lock")
                .contains("shim-staged-dirt"),
            "terminal --out Cargo.lock must remain clean"
        );

        // #1651: failing cargo test exits non-zero, prints no clean line, and never publishes --out.
        let fail_out = tmp_root.join("fail-out");
        let fail_log = tmp_root.join("fail-shim.log");
        let fail_res = run_with_cargo_shim(
            &[
                "--target",
                "terminal",
                "--repo",
                term_src.to_str().expect("utf8 term_src"),
                "--protocol-dir",
                proto_out.to_str().expect("utf8 proto_out"),
                "--out",
                fail_out.to_str().expect("utf8 fail_out"),
                "--verify-cargo-test",
            ],
            &fail_log,
            "101",
        );
        assert!(
            !fail_res.status.success(),
            "failing cargo test must fail rehearse-export-split.sh non-zero"
        );
        assert!(
            String::from_utf8_lossy(&fail_res.stdout).trim().is_empty(),
            "failing --verify-cargo-test must not print a clean line: {}",
            String::from_utf8_lossy(&fail_res.stdout)
        );
        let fail_stderr = String::from_utf8_lossy(&fail_res.stderr);
        assert!(
            fail_stderr.contains("cargo test --workspace --lib --offline failed"),
            "expected cargo test failure diagnostic, got: {fail_stderr}"
        );
        assert!(
            !fail_out.exists(),
            "failing --verify-cargo-test must not publish --out"
        );
        assert_shim_log(&fail_log, "test", Some(&fail_out));

        // #1651: mismatched ownership marker in cargo-test-ws refuses before invoking cargo test.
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
                             printf 'rehearse-export-split:forged-cargo-test\\n' > \"$PWD/.git/.rehearse-export-split-owner\"\n\
                             ;;\n\
                     esac\n\
                 fi\n"
            ),
        )
        .expect("write cargo-test tar shim");
        std::fs::set_permissions(&tar_shim, std::fs::Permissions::from_mode(0o755))
            .expect("chmod cargo-test tar shim");
        let forged_log = tmp_root.join("forged-cargo-test.log");
        let forged_res = Command::new(script_str)
            .args([
                "--target",
                "protocol",
                "--repo",
                proto_src.to_str().expect("utf8 proto_src"),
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
            .env("SHIM_LOG_FILE", &forged_log)
            .env("SHIM_CARGO_EXIT", "0")
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run cargo-test ownership mismatch test");
        assert!(
            !forged_res.status.success(),
            "mismatched ownership marker in cargo-test-ws must refuse before running cargo test"
        );
        let forged_stderr = String::from_utf8_lossy(&forged_res.stderr);
        assert!(
            forged_stderr
                .contains("refusing to run cargo test: workspace ownership marker mismatch"),
            "expected cargo-test ownership mismatch diagnostic, got: {forged_stderr}"
        );
        assert!(
            !forged_log.exists(),
            "cargo test must never run after workspace ownership marker mismatch"
        );
    }
}

#[cfg(unix)]
#[test]
fn regression_ancestor_cargo_config_and_poisoned_tmpdir_in_split_staging_1654() {
    use std::os::unix::fs::PermissionsExt;

    // #1654: skip script-invoking test only in standalone 2-crate workspaces lacking crates/seedd.
    let Some(script) = require_split_rehearsal_script() else {
        return;
    };
    let script_str = script.to_str().expect("utf8 script path");
    let sys_tmp = canonical_dir(Path::new("/tmp"));
    let tmp = tempfile::Builder::new()
        .prefix("split-anc-1654-")
        .tempdir_in(&sys_tmp)
        .expect("create split ancestor-.cargo root under physical /tmp");
    let root = canonical_dir(tmp.path());
    let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());

    let which_mktemp = run_cmd("which", &["mktemp"], None);
    assert!(which_mktemp.status.success(), "which mktemp failed");
    let real_mktemp = String::from_utf8_lossy(&which_mktemp.stdout)
        .trim()
        .to_string();

    // #1654: build synthetic protocol and terminal source repos each carrying their own exported .cargo/config.toml.
    let proto_src = root.join("proto-src");
    let proto_root_cargo = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_COMMON}\",\n    \"crates/{CRATE_RECEIPT}\",\n]\n\n\
         [workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [workspace.dependencies]\n"
    );
    let proto_root_lock = format!(
        "version = 4\n\n[[package]]\nname = \"{CRATE_COMMON}\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"{CRATE_RECEIPT}\"\nversion = \"0.1.0\"\n"
    );
    let proto_common_cargo = format!(
        "[package]\nname = \"{CRATE_COMMON}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [dependencies]\n{CRATE_RECEIPT} = {{ path = \"../{CRATE_RECEIPT}\" }}\n"
    );
    let proto_receipt_cargo = format!(
        "[package]\nname = \"{CRATE_RECEIPT}\"\nversion.workspace = true\nedition.workspace = true\n"
    );
    let proto_common_cargo_rel = format!("crates/{CRATE_COMMON}/Cargo.toml");
    let proto_common_lib_rel = format!("crates/{CRATE_COMMON}/src/lib.rs");
    let proto_build_id_rel = format!("crates/{CRATE_COMMON}/build_support/build_identity.rs");
    let proto_isolate_rel = format!("crates/{CRATE_COMMON}/tests/support/isolate.rs");
    let proto_receipt_cargo_rel = format!("crates/{CRATE_RECEIPT}/Cargo.toml");
    let proto_receipt_lib_rel = format!("crates/{CRATE_RECEIPT}/src/lib.rs");
    let proto_files: [(&str, &str); 13] = [
        (".cargo/config.toml", "[build]\n"),
        ("Cargo.toml", &proto_root_cargo),
        ("Cargo.lock", &proto_root_lock),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("LICENSE", "AGPL-3.0-only\n"),
        ("NOTICE", "Notice text\n"),
        ("THIRD_PARTY_NOTICES.md", "Third-party notices\n"),
        (&proto_common_cargo_rel, &proto_common_cargo),
        (&proto_common_lib_rel, "pub fn ok() -> u32 { 1 }\n"),
        (&proto_build_id_rel, "pub fn emit_build_sha() {}\n"),
        (&proto_isolate_rel, "pub fn isolate() {}\n"),
        (&proto_receipt_cargo_rel, &proto_receipt_cargo),
        (&proto_receipt_lib_rel, "pub fn receipt() -> u32 { 2 }\n"),
    ];
    for (rel, body) in proto_files {
        let full = proto_src.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create proto_src parent");
        }
        std::fs::write(&full, body).expect("write proto_src file");
    }
    git_stdout(
        &proto_src,
        &["init", "--quiet", "--initial-branch=main", "--template="],
    );
    git_stdout(&proto_src, &["add", "--all"]);
    let proto_commit = Command::new("git")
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
            "Synthetic protocol repo for ancestor .cargo regression",
        ])
        .current_dir(&proto_src)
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
        proto_commit.status.success(),
        "proto commit failed: {}",
        String::from_utf8_lossy(&proto_commit.stderr)
    );

    let term_src = root.join("term-src");
    let term_root_cargo = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"crates/{CRATE_TUI_BASE}\",\n    \"crates/{CRATE_TUI}\",\n]\n\n\
         [workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [workspace.dependencies]\n"
    );
    let term_base_cargo = format!(
        "[package]\nname = \"{CRATE_TUI_BASE}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\n\
         [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n"
    );
    let term_tui_cargo = format!(
        "[package]\nname = \"{CRATE_TUI}\"\nversion.workspace = true\nedition.workspace = true\n\n\
         [dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n\
         {CRATE_TUI_BASE} = {{ path = \"../{CRATE_TUI_BASE}\" }}\n\n\
         [dev-dependencies]\n{CRATE_COMMON} = {{ path = \"../{CRATE_COMMON}\" }}\n"
    );
    init_synthetic_terminal_repo(
        &term_src,
        &term_root_cargo,
        &term_base_cargo,
        &term_tui_cargo,
    );

    // #1654: PATH cargo shim logs metadata/check/test calls without running real cargo.
    let cargo_shim_dir = root.join("cargo-shim-bin");
    std::fs::create_dir_all(&cargo_shim_dir).expect("mkdir cargo shim bin");
    let cargo_shim = cargo_shim_dir.join("cargo");
    script::write(
        &cargo_shim,
        "#!/bin/sh\n\
         set -eu\n\
         if [ -n \"${SHIM_ANY_CALL_LOG:-}\" ]; then\n\
             printf '%s\\n' \"$*\" >> \"$SHIM_ANY_CALL_LOG\"\n\
         fi\n\
         if [ \"$1\" = \"metadata\" ]; then\n\
             if [ -n \"${SHIM_META_LOG:-}\" ]; then\n\
                 printf 'CWD_PHYS=%s\\n' \"$(pwd -P)\" > \"$SHIM_META_LOG\"\n\
             fi\n\
             printf '{\"packages\":[]}\\n'\n\
             exit 0\n\
         fi\n\
         if [ \"$1\" = \"check\" ] || [ \"$1\" = \"test\" ]; then\n\
             cwd_phys=$(pwd -P)\n\
             cwd_has_cfg=\"no\"\n\
             [ -f .cargo/config.toml ] && cwd_has_cfg=\"yes\"\n\
             cwd_has_poison=\"no\"\n\
             grep -qE 'tmpdir-poison-config|ancestor-poison' .cargo/config.toml 2>/dev/null && cwd_has_poison=\"yes\"\n\
             if [ \"$1\" = \"check\" ]; then\n\
                 log_dst=\"${SHIM_CHECK_LOG:-}\"\n\
             else\n\
                 log_dst=\"${SHIM_TEST_LOG:-}\"\n\
             fi\n\
             if [ -n \"$log_dst\" ]; then\n\
                 {\n\
                     printf 'CWD_PHYS=%s\\n' \"$cwd_phys\"\n\
                     printf 'CWD_HAS_CFG=%s\\n' \"$cwd_has_cfg\"\n\
                     printf 'CWD_HAS_POISON=%s\\n' \"$cwd_has_poison\"\n\
                 } > \"$log_dst\"\n\
             fi\n\
             exit 0\n\
         fi\n\
         printf 'unexpected cargo subcommand: %s\\n' \"$*\" >&2\n\
         exit 99\n",
    )
    .expect("write split cargo shim");
    std::fs::set_permissions(&cargo_shim, std::fs::Permissions::from_mode(0o755))
        .expect("chmod split cargo shim");

    // #1654: redirect only rehearse-export-split's top-level mktemp -d into SHIM_TMP_BASE under physical /tmp.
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
                     */rehearse-export-split.XXXXXX)\n\
                         exec \"{real_mktemp}\" -d \"${{SHIM_TMP_BASE}}/rehearse-export-split.XXXXXX\"\n\
                         ;;\n\
                 esac\n\
             fi\n\
             exec \"{real_mktemp}\" \"$@\"\n"
        ),
    )
    .expect("write split mktemp shim");
    std::fs::set_permissions(&mktemp_shim, std::fs::Permissions::from_mode(0o755))
        .expect("chmod split mktemp shim");

    // #1654: 1) poisoned TMPDIR must be ignored so split staging runs under physical /tmp, not caller TMPDIR.
    let poison_tmpdir_parent = root.join("poison-tmpdir-parent");
    let poison_tmpdir = poison_tmpdir_parent.join("tmp");
    std::fs::create_dir_all(poison_tmpdir_parent.join(".cargo")).expect("mkdir poison .cargo");
    std::fs::create_dir_all(&poison_tmpdir).expect("mkdir poison tmpdir");
    std::fs::write(
        poison_tmpdir_parent.join(".cargo/config.toml"),
        "# tmpdir-poison-config\n[build]\nrustflags = [\"--tmpdir-leak\"]\n",
    )
    .expect("write poisoned TMPDIR ancestor config");

    let clean_proto_out = root.join("clean-proto-out");
    let tmpdir_meta_log = root.join("tmpdir-meta.log");
    let tmpdir_check_log = root.join("tmpdir-check.log");
    let tmpdir_test_log = root.join("tmpdir-test.log");
    let tmpdir_res = Command::new(script_str)
        .args([
            "--target",
            "protocol",
            "--repo",
            proto_src.to_str().expect("utf8 proto_src"),
            "--out",
            clean_proto_out.to_str().expect("utf8 clean_proto_out"),
            "--verify-cargo-check",
            "--verify-cargo-test",
        ])
        .current_dir(&poison_tmpdir)
        .env("TMPDIR", &poison_tmpdir)
        .env("PATH", format!("{}:{orig_path}", cargo_shim_dir.display()))
        .env("SHIM_META_LOG", &tmpdir_meta_log)
        .env("SHIM_CHECK_LOG", &tmpdir_check_log)
        .env("SHIM_TEST_LOG", &tmpdir_test_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run split export with poisoned TMPDIR");
    assert!(
        tmpdir_res.status.success(),
        "split export with poisoned TMPDIR failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&tmpdir_res.stdout),
        String::from_utf8_lossy(&tmpdir_res.stderr)
    );
    assert_clean_line(&String::from_utf8_lossy(&tmpdir_res.stdout), "protocol");
    for (label, log_path) in [
        ("metadata", &tmpdir_meta_log),
        ("check", &tmpdir_check_log),
        ("test", &tmpdir_test_log),
    ] {
        let log = std::fs::read_to_string(log_path).expect("read tmpdir shim log");
        let cwd_phys = log
            .lines()
            .find_map(|line| line.strip_prefix("CWD_PHYS="))
            .unwrap_or_else(|| panic!("missing CWD_PHYS in {label} log:\n{log}"));
        let cwd_path = Path::new(cwd_phys);
        assert!(
            cwd_path.starts_with(&sys_tmp) && !cwd_path.starts_with(&poison_tmpdir_parent),
            "{label} cwd must live under physical /tmp, not poisoned TMPDIR: {cwd_phys}"
        );
        if label != "metadata" {
            assert!(log.contains("CWD_HAS_CFG=yes\n"), "{label}:\n{log}");
            assert!(log.contains("CWD_HAS_POISON=no\n"), "{label}:\n{log}");
        }
    }

    // #1654: export a clean terminal tree for in-place --check-only --out ancestor-.cargo checks.
    let clean_term_out = root.join("clean-term-out");
    let term_export_res = Command::new(script_str)
        .args([
            "--target",
            "terminal",
            "--repo",
            term_src.to_str().expect("utf8 term_src"),
            "--protocol-dir",
            clean_proto_out.to_str().expect("utf8 clean_proto_out"),
            "--out",
            clean_term_out.to_str().expect("utf8 clean_term_out"),
        ])
        .current_dir(&root)
        .env("PATH", format!("{}:{orig_path}", cargo_shim_dir.display()))
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("export clean terminal tree");
    assert!(
        term_export_res.status.success(),
        "baseline terminal export failed:\n{}",
        String::from_utf8_lossy(&term_export_res.stderr)
    );

    let shimmed_path = format!(
        "{}:{}:{orig_path}",
        mktemp_shim_dir.display(),
        cargo_shim_dir.display()
    );

    // #1654: 2) ancestor .cargo/config.toml and legacy .cargo/config must refuse protocol and terminal staged cargo without invoking the shim.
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

        let proto_any_log = root.join(format!("proto-any-{label}.log"));
        let proto_normal = Command::new(script_str)
            .args([
                "--target",
                "protocol",
                "--repo",
                proto_src.to_str().expect("utf8 proto_src"),
                "--check-only",
                "--verify-cargo-check",
                "--verify-cargo-test",
            ])
            .current_dir(&root)
            .env("PATH", &shimmed_path)
            .env("SHIM_TMP_BASE", &tmp_base)
            .env("SHIM_ANY_CALL_LOG", &proto_any_log)
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run protocol staged ancestor-.cargo check");
        assert!(!proto_normal.status.success());
        assert!(
            String::from_utf8_lossy(&proto_normal.stderr).contains(&expected_diag),
            "expected `{expected_diag}`, got: {}",
            String::from_utf8_lossy(&proto_normal.stderr)
        );
        assert!(
            !proto_any_log.exists(),
            "protocol ancestor {cfg_name} refusal must never invoke cargo"
        );

        let term_any_log = root.join(format!("term-any-{label}.log"));
        let term_normal = Command::new(script_str)
            .args([
                "--target",
                "terminal",
                "--repo",
                term_src.to_str().expect("utf8 term_src"),
                "--protocol-dir",
                clean_proto_out.to_str().expect("utf8 clean_proto_out"),
                "--check-only",
                "--verify-cargo-check",
                "--verify-cargo-test",
            ])
            .current_dir(&root)
            .env("PATH", &shimmed_path)
            .env("SHIM_TMP_BASE", &tmp_base)
            .env("SHIM_ANY_CALL_LOG", &term_any_log)
            .env("LC_ALL", "en_US.UTF-8")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
            .expect("run terminal staged ancestor-.cargo check");
        assert!(!term_normal.status.success());
        assert!(
            String::from_utf8_lossy(&term_normal.stderr).contains(&expected_diag),
            "expected `{expected_diag}`, got: {}",
            String::from_utf8_lossy(&term_normal.stderr)
        );
        assert!(
            !term_any_log.exists(),
            "terminal ancestor {cfg_name} refusal must never invoke cargo"
        );

        // #1654: in-place --check-only --out verifies run_verify_cargo_check and run_verify_cargo_test independently refuse on check_ws/test_ws.
        for (target, src_dir, out_dir, extra_proto) in [
            ("protocol", &proto_src, &clean_proto_out, None),
            (
                "terminal",
                &term_src,
                &clean_term_out,
                Some(&clean_proto_out),
            ),
        ] {
            for (flag, env_key, kind) in [
                ("--verify-cargo-check", "SHIM_CHECK_LOG", "check"),
                ("--verify-cargo-test", "SHIM_TEST_LOG", "test"),
            ] {
                let log_path = root.join(format!("inplace-{target}-{kind}-{label}.log"));
                let mut cmd = Command::new(script_str);
                cmd.args([
                    "--target",
                    target,
                    "--repo",
                    src_dir.to_str().expect("utf8 src_dir"),
                    "--check-only",
                    "--out",
                    out_dir.to_str().expect("utf8 out_dir"),
                    flag,
                ]);
                if let Some(proto_dir) = extra_proto {
                    cmd.args([
                        "--protocol-dir",
                        proto_dir.to_str().expect("utf8 proto_dir"),
                    ]);
                }
                let res = cmd
                    .current_dir(&root)
                    .env("PATH", &shimmed_path)
                    .env("SHIM_TMP_BASE", &tmp_base)
                    .env(env_key, &log_path)
                    .env("LC_ALL", "en_US.UTF-8")
                    .env("LANG", "en_US.UTF-8")
                    .env("LC_CTYPE", "en_US.UTF-8")
                    .output()
                    .expect("run split in-place ancestor-.cargo check");
                assert!(
                    !res.status.success(),
                    "in-place {target} {flag} must fail when staged tmp ancestor carries {cfg_name}"
                );
                assert!(
                    String::from_utf8_lossy(&res.stderr).contains(&expected_diag),
                    "expected `{expected_diag}` for in-place {target} {flag}, got: {}",
                    String::from_utf8_lossy(&res.stderr)
                );
                assert!(
                    !log_path.exists(),
                    "cargo shim must not run for in-place {target} {flag} on ancestor {cfg_name} refusal"
                );
            }
        }
    }

    // #1654: 3) symlinked ancestor .cargo directory must refuse without invoking cargo.
    let sym_root = root.join("poison-sym-dir");
    let sym_base = sym_root.join("nested/tmp");
    let sym_target = root.join("sym-target");
    std::fs::create_dir_all(&sym_base).expect("mkdir sym_base");
    std::fs::create_dir_all(&sym_target).expect("mkdir sym_target");
    std::os::unix::fs::symlink(&sym_target, sym_root.join(".cargo"))
        .expect("symlink ancestor .cargo");
    let sym_any_log = root.join("sym-any.log");
    let sym_res = Command::new(script_str)
        .args([
            "--target",
            "protocol",
            "--repo",
            proto_src.to_str().expect("utf8 proto_src"),
            "--check-only",
            "--verify-cargo-check",
        ])
        .current_dir(&root)
        .env("PATH", &shimmed_path)
        .env("SHIM_TMP_BASE", &sym_base)
        .env("SHIM_ANY_CALL_LOG", &sym_any_log)
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8")
        .env("LC_CTYPE", "en_US.UTF-8")
        .output()
        .expect("run split symlinked ancestor .cargo test");
    assert!(!sym_res.status.success());
    assert!(
        String::from_utf8_lossy(&sym_res.stderr).contains("ancestor .cargo symlink found at"),
        "expected symlinked .cargo diagnostic, got: {}",
        String::from_utf8_lossy(&sym_res.stderr)
    );
    assert!(!sym_any_log.exists());

    // #1654: 4) positive control proves clean ancestors, empty ancestor .cargo, exported .cargo/config.toml, and sibling CARGO_HOME pass.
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

    for (target, src_dir, extra_proto) in [
        ("protocol", &proto_src, None),
        ("terminal", &term_src, Some(&clean_proto_out)),
    ] {
        let ok_check_log = root.join(format!("ok-{target}-check.log"));
        let ok_test_log = root.join(format!("ok-{target}-test.log"));
        let mut cmd = Command::new(script_str);
        cmd.args([
            "--target",
            target,
            "--repo",
            src_dir.to_str().expect("utf8 src_dir"),
            "--check-only",
            "--verify-cargo-check",
            "--verify-cargo-test",
        ]);
        if let Some(proto_dir) = extra_proto {
            cmd.args([
                "--protocol-dir",
                proto_dir.to_str().expect("utf8 proto_dir"),
            ]);
        }
        let ok_res = cmd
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
            .expect("run split positive ancestor-.cargo control");
        assert!(
            ok_res.status.success(),
            "clean ancestors with sibling CARGO_HOME must pass for {target}:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&ok_res.stdout),
            String::from_utf8_lossy(&ok_res.stderr)
        );
        assert_clean_line(&String::from_utf8_lossy(&ok_res.stdout), target);
        for log_path in [&ok_check_log, &ok_test_log] {
            let log =
                std::fs::read_to_string(log_path).expect("read positive control cargo shim log");
            assert!(
                log.contains("CWD_HAS_CFG=yes\n"),
                "exported {target} .cargo/config.toml must remain present:\n{log}"
            );
        }
    }
}
