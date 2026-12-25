use crate::credential_guard::{credential_print_refusal, credential_print_refusal_in};
use crate::credential_search_guard::WORD_DIFF_REFUSAL;

fn fixture_git(dir: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn commit_all(dir: &std::path::Path, files: &[&str]) {
    for file in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{file} alpha\n{file} beta\n{file} gamma\n")).unwrap();
        fixture_git(dir, &["add", "-f", file]);
    }
    fixture_git(dir, &["commit", "-q", "--allow-empty", "-m", "fixture"]);
}

fn scoped_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    let dir = repo.path();
    fixture_git(dir, &["init", "-q"]);
    commit_all(dir, &["gone.d/.netrc", "old/.netrc"]);
    fixture_git(dir, &["rm", "-q", "gone.d/.netrc"]);
    fixture_git(dir, &["mv", "old/.netrc", "moved.txt"]);
    commit_all(
        dir,
        &[
            "notes.md",
            "src/lib.rs",
            "scripts/systemd/rsid.service",
            "conf.d/.netrc",
            "plan.md/.netrc",
            "n/.docker/config.json",
        ],
    );
    commit_all(dir, &[]);
    repo
}

#[test]
fn pathspecs_that_reach_no_credential_file_scope_a_word_diff() {
    let repo = scoped_repo();
    for command in [
        "git diff --word-diff -- notes.md",
        "git diff --word-diff -- notes.md 2>&1",
        "git diff --word-diff -- notes.md 2> err.log",
        "git log -1 --oneline -p --word-diff -- scripts/systemd/rsid.service",
        "git diff --color-words HEAD~1 -- src/lib.rs '*.md'",
        "git -C scripts diff --word-diff -- systemd/rsid.service",
        "git diff --no-index --word-diff -- notes.md src/lib.rs",
        "git status; git diff --word-diff -- src | head",
        "git -c core.quotepath=false log -1 --format= -p --word-diff -- notes.md",
        "git -c core.quotePath=on diff --word-diff -- notes.md",
        "git --literal-pathspecs log -1 --format= -p --word-diff -- notes.md",
        "git --noglob-pathspecs log -p --word-diff -- notes.md",
        "git --glob-pathspecs log -p --word-diff -- notes.md",
        "git --glob-pathspecs diff --word-diff -- '**/notes.md'",
        "git --icase-pathspecs log -p --word-diff -- NOTES.MD",
    ] {
        assert_eq!(
            credential_print_refusal_in(command, Some(repo.path())),
            None,
            "{command}"
        );
    }
}

#[test]
fn pathspecs_that_may_reach_a_credential_file_do_not_scope_a_word_diff() {
    let repo = scoped_repo();
    for command in [
        "git diff --word-diff -- conf.d",
        "git log -p --word-diff=plain -- plan.md",
        "git log -p --color-words -- gone.d",
        "git log -p --follow --word-diff -- moved.txt",
        "git diff --word-diff -- 'n*.json'",
        "git diff --word-diff -- .",
        "git diff --word-diff -- ':!notes.md'",
        "git diff --word-diff -- notes.md conf.d",
        "git diff --word-diff -- notes.md 2>/dev/null .",
        "git diff --word-diff -- notes.md > out.txt conf.d",
        "git diff --word-diff -- never-tracked.md",
        "git diff --word-diff -- n*.md",
        "git diff --word-diff -- $FILE",
        "git diff --no-index --word-diff -- conf.d plan.md",
        "git log -p --full-diff --word-diff -- notes.md",
        "git -c core.quotepath=false diff --word-diff -- conf.d",
        "git -c core.quotepath=maybe diff --word-diff -- notes.md",
        "git -c core.quotepath=false -c diff.noprefix=true diff --word-diff -- notes.md",
        "git --git-dir=.git diff --word-diff -- notes.md",
        "git --literal-pathspecs diff --word-diff -- conf.d",
        "git --literal-pathspecs log -p --word-diff -- moved.txt",
        "git --noglob-pathspecs log -p --word-diff -- moved.txt",
        "git --glob-pathspecs log -p --word-diff -- ':(literal)moved.txt'",
        "git --icase-pathspecs diff --word-diff -- notes.md CONF.D",
        "git --literal-pathspecs --glob-pathspecs diff --word-diff -- notes.md",
        "cd conf.d && git diff --word-diff -- notes.md",
        "timeout 5 git diff --word-diff -- notes.md",
        "GIT_DIR=elsewhere git diff --word-diff -- notes.md",
        "bash -c 'git diff --word-diff -- notes.md'",
    ] {
        assert_eq!(
            credential_print_refusal_in(command, Some(repo.path())),
            Some(WORD_DIFF_REFUSAL),
            "{command}"
        );
    }
    assert_eq!(
        credential_print_refusal("git diff --word-diff -- notes.md"),
        Some(WORD_DIFF_REFUSAL)
    );
}
