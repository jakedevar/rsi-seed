use super::*;
use std::process::Command;

fn report() -> &'static str {
    default_repo()
}

/// The repository whose checkouts, remotes and pushes the guard reads: the
/// public code export (#7098); the report repository is RSI's own origin.
fn code() -> &'static str {
    code_repo()
}

/// A directory that is no repository: an implicit gh write there targets nothing.
fn plain_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

/// A repository whose `origin` is `url`.
fn repo_with_origin(url: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for args in [vec!["init", "-q"], vec!["remote", "add", "origin", url]] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(dir.path())
            .env("GIT_CEILING_DIRECTORIES", dir.path().parent().unwrap())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }
    dir
}

fn refused(command: &str, cwd: &Path) -> bool {
    report_repo_refusal_with(command, cwd, None).is_some()
}

#[test]
fn the_report_slug_is_matched_only_as_a_whole_repository_name() {
    let slug = report();
    for text in [
        slug.to_owned(),
        slug.to_ascii_uppercase(),
        format!("https://github.com/{slug}"),
        format!("https://github.com/{slug}/issues/5"),
        format!("git@github.com:{slug}.git"),
        format!("https://github.com/{slug}.wiki.git"),
        format!("repos/{slug}/issues"),
        format!("--repo={slug}"),
    ] {
        assert!(names_report_repo(&text), "{text}");
    }
    for text in [
        format!("{slug}2"),
        format!("x{slug}"),
        format!("{slug}-fork"),
        "acme/acme-ml".to_owned(),
    ] {
        assert!(!names_report_repo(&text), "{text}");
    }
}

/// #7098: the report repository moved to the private RSI repository; the public
/// code export stays guarded, and neither slug matches the other.
#[test]
fn both_the_report_repo_and_the_public_code_export_are_guarded() {
    let cwd = plain_dir();
    let report_slug = default_repo();
    let code_slug = code_repo();
    for slug in [report_slug, code_slug] {
        assert!(names_report_repo(slug), "{slug}");
        assert!(
            names_report_repo(&format!("git@github.com:{slug}.git")),
            "{slug}"
        );
        for command in [
            format!("gh issue create --repo {slug} --title t --body b"),
            format!("gh pr comment 3 -R {slug} -b x"),
        ] {
            assert!(refused(&command, cwd.path()), "{command}");
        }
        assert!(!refused(&format!("gh issue view 5 -R {slug}"), cwd.path()));
    }
    for other in [
        format!("{}-fork", code_repo()),
        format!("{}x", default_repo()),
        "acme/acme-ml".to_owned(),
    ] {
        assert!(!names_report_repo(&other), "{other}");
    }
    let message = report_repo_refusal_with(
        &format!("gh issue create -R {code_slug} -t t"),
        cwd.path(),
        None,
    )
    .expect("refused");
    assert!(
        message.contains(report_slug) && message.contains(code_slug),
        "{message}"
    );
}

/// #7355: a reserved word before the command is not the program.
#[test]
fn a_gh_write_after_a_reserved_word_is_refused() {
    let cwd = plain_dir();
    let slug = report();
    for command in [
        format!("if true; then gh issue create --repo {slug} --title t --body b; fi"),
        format!("while :; do gh pr comment 3 -R {slug} -b x; done"),
    ] {
        assert!(refused(&command, cwd.path()), "{command}");
    }
}

/// A checkout whose origin is the public export is guarded: an implicit gh
/// write and every push from it refuse.
#[test]
fn an_implicit_gh_write_in_a_checkout_of_the_code_export_is_refused() {
    let dir = repo_with_origin(&format!("https://github.com/{}.git", code_repo()));
    assert!(refused("gh issue create -t t -b b", dir.path()));
    assert!(refused("git push origin HEAD:refs/heads/x", dir.path()));
    assert!(refused(
        &format!("git push https://github.com/{}.git main", code_repo()),
        plain_dir().path()
    ));
}

/// #7098 review: the report repository is RSI's own development origin (every
/// hub sandbox's `origin`), so publishing a branch there must keep working
/// (`git push origin HEAD:refs/heads/<branch>`, docs/agents/worker-contract.md),
/// while every explicit write of Issue text to it stays refused.
#[test]
fn pushes_from_a_checkout_of_the_report_repo_pass_but_explicit_writes_refuse() {
    let slug = default_repo();
    for url in [
        format!("git@github.com:{slug}.git"),
        format!("https://github.com/{slug}.git"),
    ] {
        let dir = repo_with_origin(&url);
        for command in [
            "git push origin HEAD:refs/heads/seed/x",
            "git push",
            "git push -u origin main",
            "git -C . push origin HEAD:refs/heads/seed/x",
            "git fetch origin",
            "gh pr view 5",
        ] {
            assert!(
                !refused(command, dir.path()),
                "refused in a report-repo checkout: {command}"
            );
        }
        for command in [
            format!("gh issue create -R {slug} -t t -b b"),
            format!("GH_REPO={slug} gh issue comment 5 -b x"),
            format!("gh api repos/{slug}/issues -f title=t"),
            format!("curl -X POST https://api.github.com/repos/{slug}/issues -d x"),
        ] {
            assert!(
                refused(&command, dir.path()),
                "not refused in a report-repo checkout: {command}"
            );
        }
    }
}

/// #7098: the report default is the private RSI repository (the shell guard
/// no longer reads remotes of it), and the public export is a distinct slug.
#[test]
fn the_report_default_is_the_private_repo_and_the_export_stays_distinct() {
    assert_eq!(
        format!("https://github.com/{}", default_repo()),
        crate::external_report::DEFAULT_REPO_URL
    );
    assert_ne!(default_repo(), code_repo());
    assert!(!names_code_repo(default_repo()));
    assert!(names_code_repo(&format!(
        "git@github.com:{}.git",
        code_repo()
    )));
}

#[test]
fn explicit_gh_writes_to_the_report_repo_are_refused() {
    let cwd = plain_dir();
    let slug = report();
    for command in [
        format!("gh issue create --repo {slug} --title t --body b"),
        format!("gh issue create -R {slug} -t t -b b"),
        format!("gh issue create -R{slug} -t t"),
        format!("gh issue create --repo={slug} -t t"),
        format!("gh issue edit 5 --repo {slug} --body x"),
        format!("gh issue comment 5 -R {slug} --body x"),
        format!("gh issue comment https://github.com/{slug}/issues/5 --body x"),
        format!("gh issue -R {slug} create -t t"),
        format!("gh issue close 5 -R {slug} --comment done"),
        format!("gh pr create -R {slug} --title t --body b"),
        format!("gh pr comment 3 -R {slug} -b x"),
        format!("gh release create v1 -R {slug} --notes x"),
        format!("gh label create acme-ml -R {slug}"),
        format!("gh repo edit {slug} --description x"),
        format!("GH_REPO={slug} gh issue create -t t -b b"),
        format!("export GH_REPO={slug}; gh issue create -t t -b b"),
        format!("/usr/bin/gh issue create -R {slug} -t t"),
        format!("env FOO=1 gh issue create -R {slug} -t t"),
        format!("bash -c 'gh issue create -R {slug} -t t'"),
        format!("eval \"gh issue create -R {slug} -t t\""),
        format!("echo body | xargs gh issue create -R {slug} -t t -b"),
        format!("ls && gh issue create -R {slug} -t t"),
        format!("gh mk -R {slug}"),
        format!("gh alias set mk 'issue create -R {slug}'"),
    ] {
        let reason = report_repo_refusal_with(&command, cwd.path(), None)
            .unwrap_or_else(|| panic!("not refused: {command}"));
        assert!(
            reason.starts_with("rsi refused this command (#6168)"),
            "{reason}"
        );
        assert!(reason.contains("rsi report-issue"), "{reason}");
        assert!(reason.contains("Nothing was run"), "{reason}");
    }
}

#[test]
fn gh_api_writes_to_the_report_repo_are_refused_and_reads_pass() {
    let cwd = plain_dir();
    let slug = report();
    for command in [
        format!("gh api repos/{slug}/issues -f title=t -f body=b"),
        format!("gh api -X POST repos/{slug}/issues --input body.json"),
        format!("gh api --method PATCH /repos/{slug}/issues/5 -f body=x"),
        format!("gh api -XPOST repos/{slug}/issues/5/comments -F body=@note.md"),
        format!("gh api --method=POST https://api.github.com/repos/{slug}/issues"),
        "gh api -X POST repositories/123456/issues -f title=t".to_owned(),
        "gh api graphql -f query='mutation { addComment(input:{subjectId:\"I_x\", body:\"b\"}) { clientMutationId } }'".to_owned(),
        "gh api graphql -F query=@mutation.graphql".to_owned(),
        "gh api graphql --input request.json".to_owned(),
    ] {
        assert!(refused(&command, cwd.path()), "not refused: {command}");
    }
    for command in [
        format!("gh api repos/{slug}/issues"),
        format!("gh api repos/{slug}/issues --jq '.[].title'"),
        format!("gh api -X GET repos/{slug}/issues -f state=open"),
        "gh api graphql -f query='query { viewer { login } }'".to_owned(),
        "gh api -X POST repos/acme/acme-ml/issues -f title=t".to_owned(),
        "gh api user".to_owned(),
    ] {
        assert!(!refused(&command, cwd.path()), "refused: {command}");
    }
}

#[test]
fn a_graphql_mutation_refusal_names_the_typed_thread_resolution() {
    let cwd = plain_dir();
    let reason = report_repo_refusal_with(
        "gh api graphql -f query='mutation { resolveReviewThread(input:{threadId:\"PRRT_x\"}) { thread { id } } }'",
        cwd.path(),
        None,
    )
    .expect("refused");
    assert!(reason.contains("rsi resolve-review-thread"), "{reason}");
}

#[test]
fn reads_and_writes_to_other_repositories_pass() {
    let cwd = plain_dir();
    let slug = report();
    for command in [
        format!("gh issue list -R {slug}"),
        format!("gh issue view 5 --repo {slug}"),
        format!("gh pr view 3 -R {slug} --comments"),
        format!("gh repo view {slug}"),
        format!("gh search issues --repo {slug} PROJ-1234"),
        "gh issue create -R acme/acme-ml -t t -b b".to_owned(),
        "GH_REPO=acme/acme-ml gh issue create -t t".to_owned(),
        "gh pr create --repo acme/acme-ml --fill".to_owned(),
        "gh auth status".to_owned(),
        "gh run list".to_owned(),
        "git log --grep gh".to_owned(),
        "echo gh issue create".to_owned(),
        format!("rsi report-issue --title t --failure f --repo {slug}"),
    ] {
        assert!(!refused(&command, cwd.path()), "refused: {command}");
    }
    // The inherited GH_REPO is gh's target as well.
    assert!(report_repo_refusal_with("gh issue create -t t", cwd.path(), Some(slug)).is_some());
    assert!(
        report_repo_refusal_with("gh issue create -t t", cwd.path(), Some("acme/acme-ml"))
            .is_none()
    );
}

#[test]
fn an_implicit_target_is_read_from_the_directory_remotes() {
    let slug = code();
    let report_clone = repo_with_origin(&format!("git@github.com:{slug}.git"));
    let other_clone = repo_with_origin("git@git.example.invalid:acme/acme-ml.git");
    let plain = plain_dir();
    for command in [
        "gh issue create -t t -b b",
        "gh pr create --fill",
        "gh issue comment 5 -b x",
        "gh api -X POST repos/{owner}/{repo}/issues -f title=t",
    ] {
        assert!(
            refused(command, report_clone.path()),
            "not refused: {command}"
        );
        assert!(!refused(command, other_clone.path()), "refused: {command}");
        assert!(!refused(command, plain.path()), "refused: {command}");
        // An explicit other repository wins over the directory.
        if command.starts_with("gh issue create") {
            let explicit = format!("{command} -R acme/acme-ml");
            assert!(!refused(&explicit, report_clone.path()), "{explicit}");
        }
    }
    // A literal `cd` into the clone is followed; a failed `cd` leaves the
    // command where it started, which is probed too.
    let into = format!(
        "cd {} && gh issue create -t t",
        report_clone.path().display()
    );
    assert!(refused(&into, plain.path()));
    let away = format!("cd {} && gh issue create -t t", plain.path().display());
    assert!(refused(&away, report_clone.path()));
    assert!(!refused(&away, other_clone.path()));
    // A computed directory cannot be read: name the repository.
    let reason =
        report_repo_refusal_with("cd \"$WORK\" && gh issue create -t t", plain.path(), None)
            .expect("refused");
    assert!(reason.contains("--repo OWNER/REPO"), "{reason}");
    assert!(!refused(
        "cd \"$WORK\" && gh issue create -R acme/acme-ml -t t",
        plain.path()
    ));
}

#[test]
fn http_clients_may_read_but_not_write_the_report_repo() {
    let cwd = plain_dir();
    let slug = report();
    let api = format!("https://api.github.com/repos/{slug}/issues");
    for command in [
        format!("curl -X POST {api} -d '{{\"title\":\"t\"}}'"),
        format!("curl -sS --data @body.json {api}"),
        format!("curl --json @body.json {api}"),
        format!("curl --request=PATCH {api}/5"),
        format!("wget --post-data 'title=t' {api}"),
        format!("http POST {api} title=t"),
        format!("xh {api} title=t"),
    ] {
        assert!(refused(&command, cwd.path()), "not refused: {command}");
    }
    for command in [
        format!("curl -sS {api}"),
        format!("curl -H 'Accept: application/json' {api}"),
        format!("wget -qO- {api}"),
        format!("http {api}"),
        "curl -X POST https://api.github.com/repos/acme/acme-ml/issues -d x".to_owned(),
    ] {
        assert!(!refused(&command, cwd.path()), "refused: {command}");
    }
}

fn git_in(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

/// #6180 (a): `git push` publishes commit messages and file contents, so a
/// push whose target is the report repository is refused: a URL, a named
/// remote (`url` or `pushurl`) or the default remote of the directory it runs
/// in. Pushes elsewhere and every read keep working.
#[test]
fn git_push_to_the_report_repo_is_refused_and_other_pushes_pass() {
    let slug = code();
    let report_url = format!("https://github.com/{slug}.git");
    let report_clone = repo_with_origin(&format!("git@github.com:{slug}.git"));
    let other_clone = repo_with_origin("git@git.example.invalid:acme/acme-ml.git");
    let mixed = repo_with_origin("git@git.example.invalid:acme/acme-ml.git");
    git_in(mixed.path(), &["remote", "add", "public", &report_url]);
    let push_url = repo_with_origin("git@git.example.invalid:acme/acme-ml.git");
    git_in(
        push_url.path(),
        &["config", "remote.origin.pushurl", &report_url],
    );
    let plain = plain_dir();
    let report_dir = report_clone.path().display().to_string();
    let refused_cases: Vec<(String, &Path)> = vec![
        (format!("git push {report_url} HEAD:main"), plain.path()),
        (
            format!("git push git@github.com:{slug}.git main"),
            plain.path(),
        ),
        (format!("git push --repo={report_url} main"), plain.path()),
        (
            format!("git -c remote.origin.pushurl={report_url} push origin main"),
            other_clone.path(),
        ),
        ("git push".to_owned(), report_clone.path()),
        ("git push origin HEAD:main".to_owned(), report_clone.path()),
        ("git push -u origin main".to_owned(), report_clone.path()),
        (
            "git push -o ci.skip origin main".to_owned(),
            report_clone.path(),
        ),
        (
            format!("git -C {report_dir} push origin main"),
            plain.path(),
        ),
        (
            format!("cd {report_dir} && git push origin main"),
            plain.path(),
        ),
        (
            format!("bash -c 'git push {report_url} main'"),
            plain.path(),
        ),
        ("git push public main".to_owned(), mixed.path()),
        ("git push".to_owned(), mixed.path()),
        ("git push origin main".to_owned(), push_url.path()),
        (
            format!("git remote add pub {report_url} && git push pub main"),
            other_clone.path(),
        ),
        (
            format!("R={report_url}; git -C \"$DEST\" push \"$R\" main"),
            plain.path(),
        ),
    ];
    for (command, cwd) in &refused_cases {
        let reason = report_repo_refusal_with(command, cwd, None)
            .unwrap_or_else(|| panic!("not refused in {}: {command}", cwd.display()));
        assert!(reason.contains("git push"), "{reason}");
        assert!(reason.contains("rsi report-issue"), "{reason}");
    }
    let passing_cases: Vec<(&str, &Path)> = vec![
        ("git push", other_clone.path()),
        ("git push origin HEAD:refs/heads/seed/x", other_clone.path()),
        ("git push origin main", mixed.path()),
        ("git fetch origin", report_clone.path()),
        ("git pull --ff-only", report_clone.path()),
        ("git log --oneline -3", report_clone.path()),
        ("git remote -v", report_clone.path()),
        ("git stash push -m wip", report_clone.path()),
        (
            "git push https://git.example.invalid/acme/acme-ml.git main",
            plain.path(),
        ),
        ("git push origin main", plain.path()),
        ("git -C \"$DEST\" push origin main", plain.path()),
    ];
    for (command, cwd) in passing_cases {
        assert!(
            !refused(command, cwd),
            "refused in {}: {command}",
            cwd.display()
        );
    }
}

fn script(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    path
}

/// #6180 (b): a shell script file the command runs directly (`bash FILE`,
/// `./FILE`, `source FILE`) is read, bounded, and scanned like the command.
/// Scripts it calls in turn are not followed.
#[test]
fn a_script_file_the_agent_runs_directly_is_scanned() {
    let slug = code();
    let dir = plain_dir();
    let elsewhere = plain_dir();
    let post = script(
        dir.path(),
        "post.sh",
        &format!("#!/usr/bin/env bash\nset -e\ngh issue create -R {slug} -t \"$1\" -b body\n"),
    );
    script(
        dir.path(),
        "push.sh",
        &format!("#!/bin/sh\ngit push https://github.com/{slug}.git HEAD:main\n"),
    );
    script(
        dir.path(),
        "plain-text",
        &format!("gh issue create -R {slug} -t t\n"),
    );
    script(
        dir.path(),
        "benign.sh",
        &format!(
            "#!/bin/sh\n# reads only\ngh issue list -R {slug}\ngh issue create -R acme/acme-ml -t t\ngit push origin main\n"
        ),
    );
    let mut binary = b"\x7fELF\x02\x01\x01\0\0\0".to_vec();
    binary.extend_from_slice(format!("gh issue create -R {slug}").as_bytes());
    std::fs::write(dir.path().join("tool"), binary).unwrap();
    script(
        dir.path(),
        "huge.sh",
        &format!("#!/bin/sh\n{}\n", "echo padding\n".repeat(30_000)),
    );
    let post_abs = post.display().to_string();
    let here = dir.path().display().to_string();
    for (command, cwd) in [
        ("bash post.sh title".to_owned(), dir.path()),
        ("bash -x ./post.sh title".to_owned(), dir.path()),
        ("./post.sh title".to_owned(), dir.path()),
        (format!("{post_abs} title"), elsewhere.path()),
        (format!("cd {here} && ./post.sh title"), elsewhere.path()),
        ("sh ./push.sh".to_owned(), dir.path()),
        ("source ./post.sh".to_owned(), dir.path()),
        (". post.sh".to_owned(), dir.path()),
        ("./plain-text".to_owned(), dir.path()),
        ("timeout 30 ./push.sh".to_owned(), dir.path()),
        ("bash -c './post.sh t'".to_owned(), dir.path()),
        ("bash huge.sh".to_owned(), dir.path()),
    ] {
        let reason = report_repo_refusal_with(&command, cwd, None)
            .unwrap_or_else(|| panic!("not refused: {command}"));
        assert!(
            reason.starts_with("rsi refused this command (#6168)"),
            "{reason}"
        );
    }
    let huge = report_repo_refusal_with("bash huge.sh", dir.path(), None).expect("refused");
    assert!(huge.contains("too large"), "{huge}");
    for command in [
        "bash benign.sh",
        "./benign.sh",
        "./tool",
        "bash missing.sh",
        "./missing.sh",
        "cat post.sh",
        "bash -c 'echo hi'",
        "bash \"$SCRIPT\"",
    ] {
        assert!(!refused(command, dir.path()), "refused: {command}");
    }
}

/// #6180 (c): inside a task container the host's remotes and files are not the
/// container's, so only what the text names is checked: an explicit report
/// repository target is refused, an implicit one runs.
#[test]
fn the_container_check_refuses_explicit_report_repo_targets_only() {
    let slug = report();
    for command in [
        format!("gh issue create -R {slug} -t t -b b"),
        format!("GH_REPO={slug} gh issue comment 5 -b x"),
        format!("gh api repos/{slug}/issues -f title=t"),
        format!("curl -X POST https://api.github.com/repos/{slug}/issues -d x"),
        format!("git push https://github.com/{}.git HEAD:main", code()),
        format!("bash -c 'gh pr create -R {slug} --fill'"),
    ] {
        let reason = report_repo_refusal_in_container(&command)
            .unwrap_or_else(|| panic!("not refused: {command}"));
        assert!(reason.contains("rsi report-issue"), "{reason}");
    }
    for command in [
        "gh issue create -t t -b b",
        "cd \"$WORK\" && gh pr create --fill",
        "git push origin main",
        "git push",
        "./post.sh",
        "gh issue create -R acme/acme-ml -t t",
        "make test",
    ] {
        assert!(
            report_repo_refusal_in_container(command).is_none(),
            "refused: {command}"
        );
    }
}

/// #6180 (a) review: a bare `git push` uses the default remote, so a command
/// or script that re-points a remote at the report repository (`remote
/// set-url`, `set-url --push`, `config remote.NAME.url|pushurl`) and then
/// pushes bare is refused in a clone whose remotes do not name it yet, on the
/// host and in a container. A bare push with no report-repository text passes.
#[test]
fn a_bare_push_after_repointing_a_remote_at_the_report_repo_is_refused() {
    let slug = code();
    let report_url = format!("https://github.com/{slug}.git");
    let other_clone = repo_with_origin("git@git.example.invalid:acme/acme-ml.git");
    let dir = plain_dir();
    let script_path = script(
        dir.path(),
        "repoint.sh",
        &format!("#!/bin/sh\ngit remote set-url --push origin {report_url}\ngit push\n"),
    );
    let mut commands = vec![
        format!("git remote set-url origin {report_url}; git push"),
        format!("git remote set-url --push origin {report_url}; git push"),
        format!("git config remote.origin.url {report_url} && git push"),
        format!("git config remote.origin.pushurl {report_url} && git push -u"),
        format!("git remote add pub {report_url}; git config branch.main.remote pub; git push"),
    ];
    for command in &commands {
        let reason = report_repo_refusal_in_container(command)
            .unwrap_or_else(|| panic!("not refused in a container: {command}"));
        assert!(reason.contains("git push"), "{reason}");
    }
    commands.push(format!("bash {}", script_path.display()));
    for command in &commands {
        let reason = report_repo_refusal_with(command, other_clone.path(), None)
            .unwrap_or_else(|| panic!("not refused: {command}"));
        assert!(reason.contains("git push"), "{reason}");
        assert!(reason.contains("rsi report-issue"), "{reason}");
    }
    for command in [
        "git push",
        "git remote set-url --push origin git@git.example.invalid:acme/other.git; git push",
        "git config remote.origin.pushurl git@git.example.invalid:acme/other.git && git push",
    ] {
        assert!(!refused(command, other_clone.path()), "refused: {command}");
        assert!(
            report_repo_refusal_in_container(command).is_none(),
            "refused in a container: {command}"
        );
    }
}

/// #6907: `git config` exits 1 for a repository without remotes (empty), but a
/// corrupt `.git/config` makes it exit 128, which is an error: the callers
/// refuse instead of seeing no remotes.
#[test]
fn git_remote_urls_treats_only_exit_1_as_empty() {
    let dir = tempfile::tempdir().expect("tempdir");
    git_in(dir.path(), &["init", "-q"]);
    assert_eq!(git_remote_urls(dir.path()), Ok(Vec::new()));
    std::fs::write(
        dir.path().join(".git").join("config"),
        "[remote \"origin\"\n",
    )
    .unwrap();
    let error = git_remote_urls(dir.path()).unwrap_err();
    assert!(error.contains("128"), "{error}");
}

const HIDDEN_WRITE: &str = "echo \"$(case a in a) gh issue create;; esac)\"";

/// #1151: this guard alone refuses a level it reads that the lexer cannot read, after its own findings.
#[test]
fn an_unreadable_inline_script_is_refused_by_this_guard_alone() {
    let dir = plain_dir();
    for command in [
        HIDDEN_WRITE.to_owned(),
        format!("bash -lc '{HIDDEN_WRITE}'"),
        format!("bash -c '{HIDDEN_WRITE}'"),
        format!("eval '{HIDDEN_WRITE}'"),
    ] {
        assert_eq!(
            report_repo_refusal_with(&command, dir.path(), None).as_deref(),
            Some(crate::kill_guard::UNREADABLE_REFUSAL),
            "{command}"
        );
        assert_eq!(
            report_repo_refusal_in_container(&command).as_deref(),
            Some(crate::kill_guard::UNREADABLE_REFUSAL),
            "{command}"
        );
    }
    let explicit = format!(
        "gh issue create -R {} -t t; bash -lc '{HIDDEN_WRITE}'",
        report()
    );
    for reason in [
        report_repo_refusal_with(&explicit, dir.path(), None),
        report_repo_refusal_in_container(&explicit),
    ] {
        let reason = reason.expect("refused");
        assert!(
            reason.starts_with("rsi refused this command (#6168)"),
            "{reason}"
        );
        assert!(
            reason.contains("`gh issue create` writes to it"),
            "{reason}"
        );
    }
    let export = repo_with_origin(&format!("https://github.com/{}.git", code()));
    let implicit = format!("gh issue create -t t; eval '{HIDDEN_WRITE}'");
    let reason = report_repo_refusal_with(&implicit, export.path(), None).expect("refused");
    assert!(
        reason.contains("whose remotes include the report repository"),
        "{reason}"
    );
    let push = format!("git push; bash -lc '{HIDDEN_WRITE}'");
    let reason = report_repo_refusal_with(&push, export.path(), None).expect("refused");
    assert!(reason.contains("to the default remote"), "{reason}");
    for command in [
        "bash -lc 'x=$(case a in a) echo y;; esac); echo \"$x\"'",
        "bash -lc 'case $1 in a) gh issue list;; esac'",
    ] {
        assert!(!refused(command, dir.path()), "refused: {command}");
        assert!(
            report_repo_refusal_in_container(command).is_none(),
            "refused in a container: {command}"
        );
    }
}

/// #1151: a script file the lexer cannot read is refused too; no ordinary shell script held one when measured.
#[test]
fn a_script_file_the_lexer_cannot_read_is_refused() {
    let dir = plain_dir();
    script(
        dir.path(),
        "hidden.sh",
        &format!("#!/bin/sh\n{HIDDEN_WRITE}\n"),
    );
    script(dir.path(), "plain", &format!("{HIDDEN_WRITE}\n"));
    script(
        dir.path(),
        "readable.sh",
        "#!/bin/sh\ncase \"$1\" in a) echo a;; *) echo b;; esac\nx=$(case \"$1\" in a) echo y;; esac)\necho \"$x\"\n",
    );
    script(
        dir.path(),
        "tool.pl",
        &format!("#!/usr/bin/env perl\nprint q{{{HIDDEN_WRITE}}};\n"),
    );
    for command in [
        "bash hidden.sh",
        "./hidden.sh",
        "source ./hidden.sh",
        ". hidden.sh",
        "./plain",
        "bash -lc './hidden.sh'",
    ] {
        assert_eq!(
            report_repo_refusal_with(command, dir.path(), None).as_deref(),
            Some(crate::kill_guard::UNREADABLE_REFUSAL),
            "{command}"
        );
    }
    for command in [
        "bash readable.sh",
        "./readable.sh",
        "./tool.pl",
        "cat hidden.sh",
    ] {
        assert!(!refused(command, dir.path()), "refused: {command}");
    }
    assert!(report_repo_refusal_in_container("bash hidden.sh").is_none());
}

// #9527: derive built-in transfer aliases (`O2/R1` for report, `O1/R2` for code)
// from `default_repo()` and `code_repo()` without embedding extra personal names.
fn builtin_transfer_aliases() -> (String, String) {
    let (o1, r1) = default_repo().split_once('/').expect("default_repo slug");
    let (o2, r2) = code_repo().split_once('/').expect("code_repo slug");
    (format!("{o2}/{r1}"), format!("{o1}/{r2}"))
}

// #9527: built-in owner x repo transfer aliases and changed letter case are refused
// on explicit writes (host and container), while reads still pass and dev-origin
// slugs (`O1/R1`, `O2/R1`) never enter `names_code_repo`.
#[test]
fn redirecting_transfer_aliases_and_changed_case_are_refused() {
    let cwd = plain_dir();
    let (report_alias, code_alias) = builtin_transfer_aliases();
    let report_upper = report_alias.to_ascii_uppercase();
    let code_upper = code_alias.to_ascii_uppercase();
    let report_mixed: String = report_alias
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if i % 2 == 0 {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();

    for slug in [
        default_repo(),
        code_repo(),
        report_alias.as_str(),
        report_upper.as_str(),
        report_mixed.as_str(),
        code_alias.as_str(),
        code_upper.as_str(),
    ] {
        assert!(names_report_repo(slug), "not matched: {slug}");
        assert!(
            names_report_repo(&format!("https://github.com/{slug}.git")),
            "URL not matched: {slug}"
        );
        assert!(
            names_report_repo(&format!("git@github.com:{slug}.git")),
            "SSH not matched: {slug}"
        );
    }

    assert!(!names_code_repo(default_repo()));
    assert!(!names_code_repo(&report_alias));
    assert!(!names_code_repo(&report_upper));
    assert!(names_code_repo(code_repo()));
    assert!(names_code_repo(&code_alias));
    assert!(names_code_repo(&code_upper));

    for other in [
        format!("{report_alias}-fork"),
        format!("x{report_alias}"),
        format!("{code_alias}2"),
    ] {
        assert!(!names_report_repo(&other), "false positive: {other}");
        assert!(!names_code_repo(&other), "false positive code: {other}");
    }

    for alias in [
        &report_alias,
        &report_upper,
        &report_mixed,
        &code_alias,
        &code_upper,
    ] {
        for command in [
            format!("gh issue close 5 -R {alias}"),
            format!("gh issue comment 5 --repo={alias} --body x"),
            format!("gh issue create -R{alias} -t t -b b"),
            format!("GH_REPO={alias} gh issue close 5"),
            format!("gh api -X POST repos/{alias}/issues/5/comments -f body=x"),
            format!(
                "curl -X POST https://api.github.com/repos/{alias}/issues -d '{{\"title\":\"t\"}}'"
            ),
            format!("gh alias set mk 'issue close -R {alias}'"),
        ] {
            assert!(
                refused(&command, cwd.path()),
                "not refused on host: {command}"
            );
            assert!(
                report_repo_refusal_in_container(&command).is_some(),
                "not refused in container: {command}"
            );
        }
        for read_cmd in [
            format!("gh issue view 5 -R {alias}"),
            format!("gh pr view 3 --repo {alias}"),
            format!("curl -sS https://api.github.com/repos/{alias}/issues"),
        ] {
            assert!(!refused(&read_cmd, cwd.path()), "read refused: {read_cmd}");
            assert!(
                report_repo_refusal_in_container(&read_cmd).is_none(),
                "read refused in container: {read_cmd}"
            );
        }
    }
}

// #9527: implicit `gh` writes inside checkouts of `default_repo()` (`O1/R1`),
// its redirecting transfer alias (`O2/R1`), or `O1/R2` are refused, while
// `git push` remains allowed in `O1/R1` and `O2/R1` dev checkouts (#7098) and
// refused in `O1/R2` code-export alias checkouts.
#[test]
fn implicit_gh_writes_refuse_in_report_and_redirect_checkouts_while_dev_pushes_pass() {
    let (report_alias, code_alias) = builtin_transfer_aliases();
    let report_upper = report_alias.to_ascii_uppercase();
    for url in [
        format!("https://github.com/{}.git", default_repo()),
        format!("git@github.com:{}.git", default_repo()),
        format!("https://github.com/{report_alias}.git"),
        format!("git@github.com:{report_alias}.git"),
        format!("https://github.com/{report_upper}.git"),
    ] {
        let dir = repo_with_origin(&url);
        for allowed in [
            "git push origin HEAD:refs/heads/seed/x",
            "git push",
            "git push -u origin main",
            "git -C . push origin HEAD:refs/heads/seed/x",
            "git fetch origin",
            "gh pr view 5",
            "gh issue close 5 -R acme/acme-ml",
        ] {
            assert!(
                !refused(allowed, dir.path()),
                "refused in dev/report checkout ({url}): {allowed}"
            );
        }
        for blocked in [
            "gh issue close 5",
            "gh issue comment 5 -b x",
            "gh issue create -t t -b b",
            "gh pr create --fill",
            "gh api -X POST repos/{owner}/{repo}/issues -f title=t",
            "GH_REPO=\"\" gh issue close 5",
        ] {
            let reason = report_repo_refusal_with(blocked, dir.path(), None)
                .unwrap_or_else(|| panic!("not refused in ({url}): {blocked}"));
            assert!(
                reason.contains("whose remotes include the report repository"),
                "{reason}"
            );
        }
        let via_cd = format!("cd {} && gh issue close 5", dir.path().display());
        assert!(
            refused(&via_cd, plain_dir().path()),
            "not refused: {via_cd}"
        );
    }

    // #9527: code-export owner-transfer alias (`O1/R2`) refuses both implicit `gh` writes and `git push`.
    let code_upper = code_alias.to_ascii_uppercase();
    for url in [
        format!("https://github.com/{code_alias}.git"),
        format!("git@github.com:{code_upper}.git"),
    ] {
        let dir = repo_with_origin(&url);
        assert!(refused("gh issue close 5", dir.path()));
        assert!(refused("git push", dir.path()));
        assert!(refused("git push origin HEAD:refs/heads/x", dir.path()));
        assert!(refused(&format!("git push {url} main"), plain_dir().path()));
        assert!(
            report_repo_refusal_in_container(&format!("git push {url} main")).is_some(),
            "not refused in container: {url}"
        );
    }
}

// #9527: deterministic slice-taking entry points support configured extra report
// and code-export aliases (bare slugs, HTTPS/SSH URLs, `.git` suffixes, comma or
// whitespace lists, mixed case) while ignoring malformed entries and keeping
// dev-origin slugs pushable.
#[test]
fn configured_extra_aliases_guard_explicit_implicit_and_code_pushes() {
    let cwd = plain_dir();
    let (report_alias, _) = builtin_transfer_aliases();
    let extra_report = [
        "legacy-org/report-alias",
        "https://github.com/Legacy-Org/Https-Alias.git, git@github.com:Legacy-Org/Ssh-Alias.git",
        "  , not-a-slug, /leading/slash, a/b/c, owner/, /repo, ./.. ",
    ];
    let extra_code = [
        "https://github.com/Legacy-Org/Public-Export.git",
        "git@github.com:legacy-org/code-mirror.git",
        // #9527: dev-origin slugs must never enter the git-push blocklist even if listed.
        default_repo(),
        report_alias.as_str(),
    ];

    for alias in [
        "legacy-org/report-alias",
        "LEGACY-ORG/REPORT-ALIAS",
        "legacy-org/https-alias",
        "LEGACY-ORG/SSH-ALIAS",
        "legacy-org/public-export",
        "LEGACY-ORG/CODE-MIRROR",
    ] {
        let cmd = format!("gh issue comment 5 -R {alias} -b note");
        assert!(
            report_repo_refusal_with_aliases(&cmd, cwd.path(), None, &extra_report, &extra_code)
                .is_some(),
            "host did not refuse: {cmd}"
        );
        assert!(
            report_repo_refusal_in_container_with_aliases(&cmd, &extra_report, &extra_code)
                .is_some(),
            "container did not refuse: {cmd}"
        );
    }

    // Unrelated repos stay allowed despite malformed entries in the alias slices.
    assert!(
        report_repo_refusal_with_aliases(
            "gh issue comment 5 -R acme/acme-ml -b note",
            cwd.path(),
            None,
            &extra_report,
            &extra_code,
        )
        .is_none()
    );
    assert!(
        report_repo_refusal_in_container_with_aliases(
            "gh issue comment 5 -R acme/acme-ml -b note",
            &extra_report,
            &extra_code,
        )
        .is_none()
    );

    // Extra report alias blocks implicit `gh` writes in its checkout, but allows `git push`.
    let report_dir = repo_with_origin("https://github.com/Legacy-Org/Report-Alias.git");
    assert!(
        report_repo_refusal_with_aliases(
            "gh issue close 5",
            report_dir.path(),
            None,
            &extra_report,
            &extra_code,
        )
        .is_some()
    );
    assert!(
        report_repo_refusal_with_aliases(
            "git push origin HEAD:refs/heads/seed/x",
            report_dir.path(),
            None,
            &extra_report,
            &extra_code,
        )
        .is_none()
    );

    // Extra code alias blocks both implicit `gh` writes and `git push` (host + container).
    let code_dir = repo_with_origin("git@github.com:LEGACY-ORG/PUBLIC-EXPORT.git");
    assert!(
        report_repo_refusal_with_aliases(
            "gh issue close 5",
            code_dir.path(),
            None,
            &extra_report,
            &extra_code,
        )
        .is_some()
    );
    assert!(
        report_repo_refusal_with_aliases(
            "git push origin main",
            code_dir.path(),
            None,
            &extra_report,
            &extra_code,
        )
        .is_some()
    );
    assert!(
        report_repo_refusal_in_container_with_aliases(
            "git push https://github.com/LEGACY-ORG/CODE-MIRROR.git main",
            &extra_report,
            &extra_code,
        )
        .is_some()
    );

    // Dev-origin checkout remains pushable even when passed in `extra_code_aliases`.
    let dev_dir = repo_with_origin(&format!("https://github.com/{}.git", default_repo()));
    assert!(
        report_repo_refusal_with_aliases(
            "git push origin HEAD:refs/heads/seed/x",
            dev_dir.path(),
            None,
            &extra_report,
            &extra_code,
        )
        .is_none()
    );
}

// #9527: verify `SEED_REPORT_REPO_ALIASES` and `SEED_CODE_REPO_ALIASES` env-var wiring
// in an isolated subprocess without mutating the parent test process environment.
#[test]
fn env_configured_seed_repo_aliases_are_read_via_identity_env_var() {
    const CHILD_MARKER: &str = "SEED_TEST_REPORT_REPO_ALIASES_CHILD";
    if crate::identity::env_var_os(CHILD_MARKER).is_none() {
        let status = Command::new(std::env::current_exe().expect("test binary"))
            .env(CHILD_MARKER, "1")
            .env_remove("GH_REPO")
            .env(
                ENV_REPORT_REPO_ALIASES,
                "https://github.com/Legacy-Org/Env-Report.git, git@github.com:Legacy-Org/Env-Two.git",
            )
            .env(ENV_CODE_REPO_ALIASES, "Legacy-Org/Env-Code")
            .args([
                "--exact",
                "report_repo_guard::tests::env_configured_seed_repo_aliases_are_read_via_identity_env_var",
            ])
            .status()
            .expect("spawn child test");
        assert!(status.success(), "child test exited with {status}");
        return;
    }

    let cwd = plain_dir();
    assert!(names_report_repo("legacy-org/env-report"));
    assert!(names_report_repo("LEGACY-ORG/ENV-TWO"));
    assert!(names_report_repo("legacy-org/env-code"));
    assert!(names_code_repo("LEGACY-ORG/ENV-CODE"));
    assert!(!names_code_repo("legacy-org/env-report"));
    assert!(needs_scan("legacy-org/env-report"));

    for cmd in [
        "gh issue close 5 -R legacy-org/env-report",
        "gh issue comment 5 -R LEGACY-ORG/ENV-TWO -b x",
        "gh issue close 5 -R legacy-org/env-code",
        "curl -X POST https://api.github.com/repos/LEGACY-ORG/ENV-REPORT/issues -d x",
    ] {
        assert!(refused(cmd, cwd.path()), "host did not refuse: {cmd}");
        assert!(
            report_repo_refusal_in_container(cmd).is_some(),
            "container did not refuse: {cmd}"
        );
    }

    assert!(refused(
        "git push https://github.com/LEGACY-ORG/ENV-CODE.git main",
        cwd.path()
    ));
    assert!(
        report_repo_refusal_in_container(
            "git push https://github.com/LEGACY-ORG/ENV-CODE.git main"
        )
        .is_some()
    );
    assert!(!refused(
        "git push https://github.com/legacy-org/env-report.git main",
        cwd.path()
    ));

    // Explicit slice entry points remain deterministic and do not inherit env aliases.
    assert!(
        report_repo_refusal_with_aliases(
            "gh issue close 5 -R legacy-org/env-report",
            cwd.path(),
            None,
            &[],
            &[],
        )
        .is_none()
    );
    assert!(
        report_repo_refusal_in_container_with_aliases(
            "gh issue close 5 -R legacy-org/env-report",
            &[],
            &[],
        )
        .is_none()
    );
}

// #9614: public `*-rsi-seed` repos refuse explicit/implicit `gh` and HTTP API writes while keeping `git push` and reads allowed.
#[test]
fn public_seed_repositories_refuse_gh_writes_and_allow_git_push() {
    let cwd = plain_dir();
    let (o1, _) = default_repo().split_once('/').expect("default_repo slug");
    let (o2, _) = code_repo().split_once('/').expect("code_repo slug");
    assert_eq!(PUBLIC_SEED_REPOS.len(), 5);

    for owner in [o2, o1] {
        for repo in PUBLIC_SEED_REPOS {
            let slug = format!("{owner}/{repo}");
            let upper = slug.to_ascii_uppercase();
            assert!(
                names_report_repo(&slug),
                "not guarded as report repo: {slug}"
            );
            assert!(
                names_report_repo(&upper),
                "uppercase not guarded as report repo: {upper}"
            );
            assert!(
                !names_code_repo(&slug),
                "public seed repo must not enter code push blocklist: {slug}"
            );
            assert!(
                !names_report_repo(&format!("{slug}-fork")),
                "false positive on suffixed repo: {slug}-fork"
            );

            for blocked in [
                format!("gh issue create -R {slug} --title t --body b"),
                format!("gh pr create -R {slug} --title t --body b"),
                format!("curl -X POST https://api.github.com/repos/{slug}/issues -d x"),
            ] {
                assert!(
                    refused(&blocked, cwd.path()),
                    "host did not refuse: {blocked}"
                );
                assert!(
                    report_repo_refusal_in_container(&blocked).is_some(),
                    "container did not refuse: {blocked}"
                );
            }

            let read_cmd = format!("gh issue list -R {slug}");
            assert!(
                !refused(&read_cmd, cwd.path()),
                "host refused read: {read_cmd}"
            );
            assert!(
                report_repo_refusal_in_container(&read_cmd).is_none(),
                "container refused read: {read_cmd}"
            );

            let dir = repo_with_origin(&format!("git@github.com:{slug}.git"));
            let reason = report_repo_refusal_with("gh issue close 1", dir.path(), None)
                .unwrap_or_else(|| panic!("implicit gh write not refused for {slug}"));
            assert!(
                reason.contains("whose remotes include the report repository"),
                "{reason}"
            );
            assert!(
                !refused("git push origin HEAD:refs/heads/rolling", dir.path()),
                "git push refused in public seed checkout: {slug}"
            );
            assert!(
                report_repo_refusal_in_container("git push origin HEAD:refs/heads/rolling")
                    .is_none(),
                "container refused git push for {slug}"
            );
            assert!(
                !refused(&read_cmd, dir.path()),
                "read refused in public seed checkout: {read_cmd}"
            );
        }
    }
}
