// #1270 (hub #8628 slice 3b): the content of an `xargs -a FILE` file is the input of its command, read like a here-string.

use std::path::Path;

use crate::arg_file::ARG_FILE_CAP;
use crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL;
use crate::credential_guard::{
    CREDENTIAL_PRINT_REFUSAL, credential_print_refusal, credential_print_refusal_in,
};
use crate::kill_guard::{
    BROAD_KILL_REFUSAL, UNREADABLE_REFUSAL, broad_kill_refusal, broad_kill_refusal_in,
    unreadable_refusal_in,
};

// #1270: a path as a shell word of its own: forward slashes on every platform, quoted when a directory name holds a space.
fn portable(path: &Path) -> String {
    let text = path.display().to_string().replace('\\', "/");
    if text.contains(char::is_whitespace) {
        format!("'{text}'")
    } else {
        text
    }
}

// #1270: a directory that holds a file `list` with `contents`, and the written path of that file.
fn listed(contents: &str) -> (tempfile::TempDir, String) {
    listed_bytes(contents.as_bytes())
}

fn listed_bytes(contents: &[u8]) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("list");
    std::fs::write(&path, contents).unwrap();
    let path = portable(&path);
    (dir, path)
}

fn credential(command: &str, cwd: Option<&Path>) -> Option<&'static str> {
    credential_print_refusal_in(command, cwd)
}

fn kill(command: &str, cwd: Option<&Path>) -> Option<&'static str> {
    broad_kill_refusal_in(command, cwd)
}

fn every_guard_is_unreadable(command: &str, cwd: Option<&Path>) {
    assert_eq!(
        credential(command, cwd),
        Some(UNREADABLE_REFUSAL),
        "{command:?}"
    );
    assert_eq!(kill(command, cwd), Some(UNREADABLE_REFUSAL), "{command:?}");
    assert_eq!(
        unreadable_refusal_in(command, cwd),
        Some(UNREADABLE_REFUSAL),
        "{command:?}"
    );
}

#[test]
fn a_credential_file_named_in_the_argument_file_is_refused_in_every_spelling() {
    let (dir, list) = listed(".npmrc\n");
    for command in [
        format!("xargs -a {list} cat"),
        format!("xargs -a{list} cat"),
        format!("xargs -0 -a {list} cat"),
        format!("xargs --arg-file={list} cat"),
        format!("xargs --arg-file {list} cat"),
        format!("xargs --arg {list} cat"),
        format!("xargs -a {list} head -n 1"),
        "xargs -a list cat".to_string(),
        "xargs --arg-file=list cat".to_string(),
    ] {
        assert_eq!(
            credential(&command, Some(dir.path())),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn a_cloud_credential_store_named_in_the_argument_file_is_refused() {
    let (dir, list) = listed("a.txt\n~/.aws/credentials\n");
    for command in [
        format!("xargs -a {list} cat"),
        "xargs -a list cat".to_string(),
    ] {
        assert_eq!(
            credential(&command, Some(dir.path())),
            Some(CREDENTIAL_PRINT_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn a_kill_target_named_in_the_argument_file_is_refused() {
    for (contents, command) in [
        ("-1\n", "xargs -a LIST kill -9"),
        ("-9\n-1\n", "xargs -a LIST kill"),
        ("-1\n", "xargs --arg-file=LIST kill -9"),
        ("-1\n", "xargs -0 -aLIST kill -9"),
        ("seed-job-*\n", "xargs -a LIST systemctl --user stop"),
        ("-1\n", "xargs -I{} -a LIST kill -9 {}"),
    ] {
        let (dir, list) = listed(contents);
        let command = command.replace("LIST", &list);
        assert_eq!(
            kill(&command, Some(dir.path())),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    let (dir, _) = listed("-1\n");
    assert_eq!(
        kill("xargs -a list kill -9", Some(dir.path())),
        Some(BROAD_KILL_REFUSAL)
    );
}

#[test]
fn the_argument_file_as_a_shell_program_is_read_by_both_guards() {
    let (dir, list) = listed("pkill -f x\n");
    for command in [
        format!("xargs -a {list} sh"),
        format!("xargs -a {list} bash -s"),
        format!("xargs -a {list} -I{{}} bash -c {{}}"),
        "xargs -a list sh".to_string(),
    ] {
        assert_eq!(
            kill(&command, Some(dir.path())),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    let (dir, list) = listed("cat ~/.npmrc\n");
    for command in [
        format!("xargs -a {list} sh"),
        format!("xargs -a {list} bash -s"),
        format!("xargs -a {list} -I{{}} bash -c {{}}"),
    ] {
        assert_eq!(
            credential(&command, Some(dir.path())),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
    let (dir, list) = listed("aws sts get-session-token\n");
    assert_eq!(
        credential(
            &format!("xargs -a {list} -I{{}} bash -c {{}}"),
            Some(dir.path())
        ),
        Some(CREDENTIAL_PRINT_REFUSAL)
    );
}

#[test]
fn an_input_line_replaces_the_marker_in_a_shell_script_of_a_here_string_too() {
    assert_eq!(
        broad_kill_refusal("xargs -I{} bash -c {} <<< 'pkill -f x'"),
        Some(BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs -I{} bash -c {} <<< 'aws sts get-session-token'"),
        Some(CREDENTIAL_PRINT_REFUSAL)
    );
    assert_eq!(
        broad_kill_refusal("xargs -I{} bash -c {} <<< 'echo hi'"),
        None
    );
}

#[test]
fn a_missing_directory_or_oversize_argument_file_is_unreadable() {
    let (dir, list) = listed("a.txt\n");
    let missing = portable(&dir.path().join("missing"));
    let folder = portable(dir.path());
    let big = dir.path().join("big");
    std::fs::write(&big, vec![b'a'; ARG_FILE_CAP as usize + 1]).unwrap();
    let big = portable(&big);
    let exact = dir.path().join("exact");
    std::fs::write(&exact, vec![b'a'; ARG_FILE_CAP as usize]).unwrap();
    for file in [&missing, &folder, &big] {
        every_guard_is_unreadable(&format!("xargs -a {file} cat"), Some(dir.path()));
        every_guard_is_unreadable(&format!("xargs -a {file} echo"), Some(dir.path()));
    }
    every_guard_is_unreadable("xargs -a missing cat", Some(dir.path()));
    assert_eq!(
        credential(&format!("xargs -a {list} cat"), Some(dir.path())),
        None
    );
    assert_eq!(
        credential(
            &format!("xargs -a {} cat", portable(&exact)),
            Some(dir.path())
        ),
        None
    );
}

#[cfg(unix)]
#[test]
fn a_device_argument_file_is_unreadable() {
    let (dir, _) = listed("a.txt\n");
    every_guard_is_unreadable("xargs -a /dev/null cat", Some(dir.path()));
}

#[test]
fn a_relative_argument_file_without_a_known_directory_is_unreadable() {
    let (_dir, list) = listed("a.txt\n");
    every_guard_is_unreadable("xargs -a list cat", None);
    every_guard_is_unreadable("xargs --arg-file=list.txt kill", None);
    assert_eq!(credential(&format!("xargs -a {list} cat"), None), None);
    assert_eq!(kill(&format!("xargs -a {list} kill"), None), None);
}

fn expands(template: &str) {
    let (dir, list) = listed("a.txt\n");
    let command = template.replace("LIST", &list);
    every_guard_is_unreadable(&command, Some(dir.path()));
}

#[test]
fn expands_variable() {
    expands("xargs -a $LIST cat");
}

#[test]
fn expands_quoted_variable() {
    expands("xargs -a \"$LIST\" cat");
}

#[test]
fn expands_substitution() {
    expands("xargs -a $(echo list) cat");
}

#[test]
fn expands_glob() {
    expands("xargs -a *.txt cat");
}

#[test]
fn expands_question() {
    expands("xargs -a li?t cat");
}

#[test]
fn expands_brace() {
    expands("xargs -a {list,other} cat");
}

#[test]
fn expands_tilde() {
    expands("xargs -a ~/list cat");
}

#[test]
fn expands_cd() {
    expands("cd LIST/.. && xargs -a list cat");
}

#[test]
fn an_argument_file_the_script_may_write_is_unreadable() {
    let (dir, list) = listed("a.txt\n");
    for command in [
        format!("echo hi > {list}; xargs -a {list} echo"),
        format!("echo hi >> {list}; xargs -a {list} cat"),
        format!("echo hi >{list}; xargs -a {list} cat"),
        format!("echo hi | tee {list}; xargs -a {list} cat"),
        format!("cp other {list}; xargs -a {list} cat"),
        format!("mv other {list}; xargs -a {list} cat"),
        format!("echo hi > $OUT; xargs -a {list} cat"),
        format!("bash -c 'echo hi > {list}'; xargs -a {list} cat"),
        format!("xargs -a {list} cat > {list}"),
        "echo hi > list; xargs -a list cat".to_string(),
        "printf x | tee list; xargs -a list cat".to_string(),
    ] {
        every_guard_is_unreadable(&command, Some(dir.path()));
    }
}

#[test]
fn an_argument_file_only_read_by_the_script_stays_allowed() {
    let (dir, list) = listed("a.txt\n");
    for command in [
        format!("cat {list}; xargs -a {list} cat"),
        format!("wc -l {list} && xargs -a {list} wc -l"),
        format!("echo hi > other; xargs -a {list} echo"),
        format!("xargs -a {list} cat 2>/dev/null"),
        format!("xargs -a {list} cat >/dev/null"),
    ] {
        assert_eq!(credential(&command, Some(dir.path())), None, "{command:?}");
        assert_eq!(kill(&command, Some(dir.path())), None, "{command:?}");
    }
}

#[test]
fn an_argument_file_of_harmless_text_stays_allowed() {
    let (dir, list) = listed("a.txt\nb.txt\n1234\n");
    for command in [
        format!("xargs -a {list} echo"),
        format!("xargs -a {list} wc -l"),
        format!("xargs -a {list} cat"),
        format!("xargs -0 -a {list} grep todo"),
        format!("xargs --arg-file={list} ls"),
        "xargs -a list echo".to_string(),
        "xargs -a list wc -l".to_string(),
        "xargs -a list cat".to_string(),
        "xargs -a list -I{} cp {} backup".to_string(),
    ] {
        assert_eq!(credential(&command, Some(dir.path())), None, "{command:?}");
        assert_eq!(kill(&command, Some(dir.path())), None, "{command:?}");
        assert_eq!(
            unreadable_refusal_in(&command, Some(dir.path())),
            None,
            "{command:?}"
        );
    }
    let (dir, list) = listed("1234\n");
    assert_eq!(
        kill(&format!("xargs -a {list} kill"), Some(dir.path())),
        None
    );
}

#[test]
fn commands_that_do_not_use_the_file_as_input_are_unaffected() {
    let (dir, _) = listed("-1\n");
    for command in [
        "xargs kill <<< 1234",
        "xargs -a - cat <<< ordinary.txt",
        "xargs -a /dev/stdin cat <<< ordinary.txt",
        "echo list | xargs cat",
        "cat list",
    ] {
        assert_eq!(credential(command, Some(dir.path())), None, "{command:?}");
        assert_eq!(kill(command, Some(dir.path())), None, "{command:?}");
    }
}

#[test]
fn the_callers_that_give_no_directory_keep_reading_no_argument_file() {
    for command in ["xargs -a pids kill", "xargs -a list.txt cat"] {
        assert_eq!(broad_kill_refusal(command), None, "{command:?}");
        assert_eq!(credential_print_refusal(command), None, "{command:?}");
    }
}

#[test]
fn a_dollar_sign_in_another_argument_keeps_the_directory_of_a_literal_file() {
    let (dir, _) = listed("a.txt\nb.txt\n");
    for command in [
        "xargs -a list grep 'done$'",
        "xargs -a list grep \"^x$\" ",
        "xargs -a list cat",
    ] {
        assert_eq!(credential(command, Some(dir.path())), None, "{command:?}");
        assert_eq!(kill(command, Some(dir.path())), None, "{command:?}");
    }
    let (dir, _) = listed(".npmrc\n");
    assert_eq!(
        credential("xargs -a list cat 'x$'", Some(dir.path())),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
}

#[test]
fn a_wrapper_that_changes_directory_leaves_the_argument_file_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("list"), "a.txt\n").unwrap();
    std::fs::write(dir.path().join("sub").join("list"), ".npmrc\n").unwrap();
    for command in [
        "env -C sub xargs -a list cat",
        "env --chdir=sub xargs -a list cat",
        "env --chdir sub xargs -a list cat",
        "env -iC sub xargs -a list cat",
    ] {
        every_guard_is_unreadable(command, Some(dir.path()));
    }
    assert_eq!(
        credential("env -i xargs -a list cat", Some(dir.path())),
        None
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_name_of_a_written_argument_file_is_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("actual"), "a.txt\n").unwrap();
    std::os::unix::fs::symlink("actual", dir.path().join("link")).unwrap();
    for command in [
        "cp new actual; xargs -a link cat",
        "cp new link; xargs -a actual cat",
        "echo x > actual; xargs -a link cat",
        "echo x > link; xargs -a actual cat",
        "cp new ./actual; xargs -a link cat",
    ] {
        every_guard_is_unreadable(command, Some(dir.path()));
    }
    assert_eq!(
        credential("cat actual; xargs -a link cat", Some(dir.path())),
        None
    );
}

#[test]
fn nul_separated_records_are_read_as_records() {
    let (dir, _) = listed_bytes(b"a.txt\0.npmrc\0");
    assert_eq!(
        credential("xargs -0 -a list cat", Some(dir.path())),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential("xargs --null -a list cat", Some(dir.path())),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    let (dir, _) = listed_bytes(b"echo hi\0pkill -f x\0");
    assert_eq!(
        kill("xargs -0 -a list -I{} bash -c {}", Some(dir.path())),
        Some(BROAD_KILL_REFUSAL)
    );
    let (dir, _) = listed_bytes(b"echo hi\npkill -f x\0");
    assert_eq!(
        kill("xargs -0 -a list -I{} bash -c {}", Some(dir.path())),
        Some(BROAD_KILL_REFUSAL)
    );
    let (dir, _) = listed_bytes(b"echo hi\0echo there\0");
    assert_eq!(
        kill("xargs -0 -a list -I{} bash -c {}", Some(dir.path())),
        None
    );
    let (dir, _) = listed_bytes(b"-1\0");
    assert_eq!(
        kill("xargs -0 -a list kill -9", Some(dir.path())),
        Some(BROAD_KILL_REFUSAL)
    );
}

#[test]
fn an_expansion_of_the_argument_file_is_bounded_by_the_work_budget() {
    let lines = "1\n".repeat(ARG_FILE_CAP as usize / 2);
    let (dir, _) = listed(&lines);
    let fixed = "A".repeat(60 * 1024);
    let echo = format!("xargs -a list -I{{}} echo {{}} {fixed}");
    assert_eq!(kill(&echo, Some(dir.path())), None);
    assert_eq!(credential(&echo, Some(dir.path())), None);
    let shell = format!("xargs -a list -I{{}} bash -c 'echo {{}} {fixed}'");
    assert_eq!(kill(&shell, Some(dir.path())), Some(UNREADABLE_REFUSAL));
    assert_eq!(
        credential(&shell, Some(dir.path())),
        Some(UNREADABLE_REFUSAL)
    );
    let killing = format!("xargs -a list -I{{}} kill {{}} {fixed}");
    assert_eq!(kill(&killing, Some(dir.path())), Some(UNREADABLE_REFUSAL));
}

#[test]
fn a_small_work_budget_makes_each_expansion_unreadable() {
    let (dir, _) = listed("1\n2\n3\n4\n5\n6\n7\n8\n");
    for command in [
        "xargs -a list -I{} bash -c 'echo {}'",
        "xargs -a list -I{} kill {}",
    ] {
        assert_eq!(kill(command, Some(dir.path())), None, "{command:?}");
        crate::arg_file::set_test_limit(24);
        let refused = kill(command, Some(dir.path()));
        crate::arg_file::set_test_limit(8 * 1024 * 1024);
        assert_eq!(refused, Some(UNREADABLE_REFUSAL), "{command:?}");
    }
    crate::arg_file::set_test_limit(4);
    let refused = kill("xargs -a list cat", Some(dir.path()));
    crate::arg_file::set_test_limit(8 * 1024 * 1024);
    assert_eq!(refused, Some(UNREADABLE_REFUSAL));
}

#[test]
fn a_quoted_angle_bracket_is_an_argument_and_not_a_redirect() {
    let (dir, _) = listed("a.txt\nb.txt\n");
    for command in [
        "xargs -a list rg 'Result<T>'",
        "xargs -a list grep '->'",
        "xargs -a list grep '<div>'",
        "xargs -a list rg '->.*'",
        "echo 'step ->'; xargs -a list cat",
        "xargs -a list rg \"a>\"",
    ] {
        assert_eq!(credential(command, Some(dir.path())), None, "{command:?}");
        assert_eq!(kill(command, Some(dir.path())), None, "{command:?}");
    }
    let (dir, _) = listed(".npmrc\n");
    assert_eq!(
        credential("echo 'step ->'; xargs -a list cat", Some(dir.path())),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
}

// #9277: the program word behind a leading redirection is #9270's to find; the argument file of its `xargs` is bound all the same, so an unreadable one is refused.
#[test]
fn a_leading_redirection_does_not_hide_the_argument_file() {
    let dir = tempfile::tempdir().unwrap();
    for command in [
        ">/dev/null xargs -a missing cat",
        "2>/dev/null xargs -a missing cat",
    ] {
        every_guard_is_unreadable(command, Some(dir.path()));
    }
}

#[test]
fn a_replace_string_repeated_in_the_script_is_charged_for_each_copy() {
    let record = "a".repeat(ARG_FILE_CAP as usize - 2);
    let (dir, _) = listed(&record);
    let script = "{}".repeat(16_000);
    let command = format!("xargs -a list -I{{}} bash -c '{script}'");
    assert_eq!(kill(&command, Some(dir.path())), Some(UNREADABLE_REFUSAL));
    assert_eq!(
        credential(&command, Some(dir.path())),
        Some(UNREADABLE_REFUSAL)
    );
}

#[test]
fn an_empty_replace_string_builds_no_expansions() {
    let (dir, _) = listed("-1\n");
    assert_eq!(
        kill("xargs -a list --replace= kill -9", Some(dir.path())),
        Some(BROAD_KILL_REFUSAL)
    );
    let (dir, _) = listed("1\n2\n3\n4\n");
    crate::arg_file::set_test_limit(16);
    let refused = kill("xargs -a list -I{} kill x", Some(dir.path()));
    crate::arg_file::set_test_limit(8 * 1024 * 1024);
    assert_eq!(refused, Some(UNREADABLE_REFUSAL));
}

#[test]
fn an_eval_script_reads_its_argument_file_from_an_unknown_directory() {
    let (dir, _) = listed("-1\n");
    let command = "cd sub && eval 'xargs -a list kill -9'";
    assert_eq!(kill(command, Some(dir.path())), Some(UNREADABLE_REFUSAL));
}

#[test]
fn a_null_separated_record_is_taken_literally() {
    let (dir, _) = listed_bytes(b" 'pkill -f x' \0");
    assert_eq!(
        kill("xargs -0 -a list -I{} bash -c {}", Some(dir.path())),
        None
    );
}

// #9297: a `>` quoted inside a word glued to other text is no redirect to a file; the lexer ends a command at the `&` of `2>&1`, so that spelling stays fail-closed.
#[test]
fn a_mixed_quote_angle_bracket_is_no_redirect() {
    let (dir, _) = listed("a.txt\nb.txt\n");
    for command in [
        "xargs -a list rg -e'->'",
        "xargs -a list rg --pattern='Result<T>'",
        "xargs -a list rg --pattern=\"a>b\"",
    ] {
        assert_eq!(credential(command, Some(dir.path())), None, "{command:?}");
        assert_eq!(kill(command, Some(dir.path())), None, "{command:?}");
    }
    for command in [
        "xargs -a list cat > list",
        "xargs -a list rg -e'->' > list",
        "xargs -a list cat 2>list",
        "xargs -a list cat 2>&1",
        "xargs -a list rg -e'->' 2>&1",
    ] {
        every_guard_is_unreadable(command, Some(dir.path()));
    }
}

// #9297: bytes read beyond a stat length of 0 (a Linux `/proc` file) are charged to the work budget.
#[cfg(target_os = "linux")]
#[test]
fn bytes_read_beyond_the_stat_length_are_charged() {
    let command = "xargs -a /proc/self/status cat";
    assert_eq!(kill(command, None), None);
    crate::arg_file::set_test_limit(64);
    let refused = kill(command, None);
    crate::arg_file::set_test_limit(8 * 1024 * 1024);
    assert_eq!(refused, Some(UNREADABLE_REFUSAL));
}

// #9297: an `xargs -I{} fish -c {}` expansion is read as fish, like a written `-c` script: the escaped quote of fish is no bash quote.
#[test]
fn an_xargs_fish_expansion_is_read_as_fish() {
    let (dir, _) = listed(r#"grep --label='it\'s' x ~/.np""m* \'"#);
    let fish = credential("xargs -0 -a list -I{} fish -c {}", Some(dir.path()));
    assert_eq!(fish, Some(CREDENTIAL_FILE_REFUSAL));
    // #9322: the empty `""` keeps `~/.np""m*` from naming the file to the whitespace scan of the list; under `-0` the bash reading holds it in a quote, so only the fish reading refuses.
    for program in ["bash", "sh"] {
        let command = format!("xargs -0 -a list -I{{}} {program} -c {{}}");
        assert_eq!(credential(&command, Some(dir.path())), None, "{command:?}");
    }
}

// #9308: the same escaped quote hides `pkill` from the bash reading; only the fish reading of the `-0` record refuses it, so the test fails without that reading.
#[test]
fn an_xargs_fish_expansion_is_read_as_fish_by_the_kill_guard() {
    let (dir, _) = listed(r"echo 'a\'b' ; pkill x \'");
    let fish = kill("xargs -0 -a list -I{} fish -c {}", Some(dir.path()));
    assert_eq!(fish, Some(BROAD_KILL_REFUSAL));
    for program in ["bash", "sh"] {
        let command = format!("xargs -0 -a list -I{{}} {program} -c {{}}");
        assert_eq!(kill(&command, Some(dir.path())), None, "{command:?}");
    }
}

// #9322: a credential print with no credential file token is refused only by the fish reading of the `-0` record (the escaped quote hides `aws` from bash), so the refusal comes from `ScriptWalk::shell` and not from `xargs_reads_credential_file`.
#[test]
fn an_xargs_fish_expansion_is_read_as_fish_by_the_credential_print_guard() {
    let (dir, _) = listed(r"echo 'a\'b' ; aws sts get-session-token \'");
    let fish = credential("xargs -0 -a list -I{} fish -c {}", Some(dir.path()));
    assert_eq!(fish, Some(CREDENTIAL_PRINT_REFUSAL));
    for program in ["bash", "sh"] {
        let command = format!("xargs -0 -a list -I{{}} {program} -c {{}}");
        assert_eq!(credential(&command, Some(dir.path())), None, "{command:?}");
    }
}
