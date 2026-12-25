// #1266 (hub #8628): a shell program or an operand that reaches a command through standard input, `xargs` or an argument file is checked like one written on its command line.

use crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL;
use crate::credential_guard::{CREDENTIAL_PRINT_REFUSAL, credential_print_refusal};
use crate::kill_guard::{
    BARE_EXEC_INPUT_REFUSAL, BROAD_KILL_REFUSAL, UNREADABLE_REFUSAL, broad_kill_refusal,
    command_word, unreadable_refusal,
};

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

#[test]
fn a_shell_program_on_standard_input_is_checked_by_the_kill_guard() {
    for command in [
        "env bash -s <<\"EOF\"\npkill -f x\nEOF",
        "command bash <<'EOF'\npkill x\nEOF",
        "exec bash <<'EOF'\nkillall cargo\nEOF",
        "bash <<-EOF\n\tpkill x\n\tEOF",
        "bash <<< $'pkill x'",
        "bash <<< 'pkill -f x'",
        "sh -s -- arg <<'EOF'\npkill x\nEOF",
        "bash /dev/stdin <<'EOF'\npkill x\nEOF",
        "bash - <<'EOF'\npkill x\nEOF",
        "source /dev/stdin <<'EOF'\npkill x\nEOF",
        "bash <<< 'bash <<< \"pkill x\"'",
        "bash <<EOF\n\\$(pkill x)\nEOF",
        "bash <<< $'pk\\x69ll x'",
        "bash <<< $'kill -9 -1'",
        "bash <<< $'pgrep -f x | xargs kill'",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn an_unreadable_script_on_standard_input_is_unreadable() {
    for command in ["bash <<'EOF'\necho $(date\nEOF", "bash <<< 'echo $(date'"] {
        assert_eq!(
            unreadable_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn text_on_standard_input_that_no_shell_runs_is_not_refused() {
    for command in [
        "bash <<'EOF'\necho hi\nEOF",
        "bash <<< 'echo hi'",
        "cat <<EOF > notes.md\npkill is documented here\nEOF",
        "cat <<< 'pkill x'",
        "bash script.sh <<'EOF'\npkill x\nEOF",
        "bash -c 'echo hi' <<< 'pkill x'",
        "cat <<'IGNORED' <<'INPUT'\npkill x\nIGNORED\nplain\nINPUT",
    ] {
        assert_eq!(broad_kill_refusal(command), None, "{command:?}");
    }
}

#[test]
fn only_the_last_input_of_a_command_is_its_standard_input() {
    assert_eq!(
        broad_kill_refusal("bash <<'IGNORED' <<'INPUT'\npkill x\nIGNORED\necho hi\nINPUT"),
        None
    );
    assert_eq!(
        broad_kill_refusal("bash <<'IGNORED' <<'INPUT'\necho hi\nIGNORED\npkill x\nINPUT"),
        Some(BROAD_KILL_REFUSAL)
    );
}

#[test]
fn xargs_fed_targets_are_refused_like_direct_ones() {
    for command in [
        "xargs kill -9 <<< -1",
        "xargs kill <<< $'-9\\n-1'",
        "xargs kill -s KILL <<< '-1'",
        "xargs -I{} kill -9 {} <<< -1",
        "xargs -I {} kill -9 {} <<< -1",
        "printf '%s\\n' -1 | xargs kill -9 -1",
        "xargs -0 -a pids pkill -f x",
        "xargs -a pids kill -9 -1",
        "xargs --arg-file=pids killall cargo",
        "xargs systemctl --user stop <<< 'seed-job-*'",
        "xargs -n 1 systemctl --user kill <<< 'seed-job-*'",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn xargs_fed_exact_targets_stay_allowed() {
    for command in [
        "xargs kill <<< 1234",
        "xargs kill -9 <<< 1234",
        "xargs -n 1 kill -0 <<< 1234",
        "xargs -a pids kill",
        "xargs -I{} kill -9 {} <<< 1234",
        "xargs systemctl --user stop <<< 'my-unit.service'",
    ] {
        assert_eq!(broad_kill_refusal(command), None, "{command:?}");
    }
}

#[test]
fn the_xargs_wrapper_parser_never_takes_an_option_value_for_the_program() {
    for (command, program, args) in [
        ("xargs -a list kill 1", "kill", vec!["1"]),
        ("xargs -0 -a list kill 1", "kill", vec!["1"]),
        ("xargs --arg-file list kill 1", "kill", vec!["1"]),
        ("xargs --arg-file=list kill 1", "kill", vec!["1"]),
        ("xargs -I {} kill {}", "kill", vec!["{}"]),
        ("xargs -n 5 -P 2 kill", "kill", vec![]),
        ("xargs -d , -E end kill", "kill", vec![]),
        ("sudo xargs -r -a list pkill x", "pkill", vec!["x"]),
    ] {
        let words = words(command);
        let found = command_word(&words).map(|(found, rest)| (found, rest.to_vec()));
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        assert_eq!(found, Some((program, args)), "{command}");
    }
}

#[test]
fn a_shell_program_on_standard_input_is_checked_by_the_credential_guard() {
    for (command, refusal) in [
        (
            "bash <<< 'cat ~/.aws/credentials'",
            CREDENTIAL_PRINT_REFUSAL,
        ),
        (
            "env bash -s <<'EOF'\ncat ~/.aws/credentials\nEOF",
            CREDENTIAL_PRINT_REFUSAL,
        ),
        (
            "sh <<'EOF'\naws sts get-session-token\nEOF",
            CREDENTIAL_PRINT_REFUSAL,
        ),
        (
            "exec bash <<-EOF\n\tcat ~/.npmrc\n\tEOF",
            CREDENTIAL_FILE_REFUSAL,
        ),
        (
            "command bash <<< $'cat ~/.npm\\x72c'",
            CREDENTIAL_FILE_REFUSAL,
        ),
        (
            "source /dev/stdin <<'EOF'\ncat ~/.npmrc\nEOF",
            CREDENTIAL_FILE_REFUSAL,
        ),
        (
            "docker exec -i box bash -s <<'EOF'\ncat ~/.npmrc\nEOF",
            CREDENTIAL_FILE_REFUSAL,
        ),
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(refusal),
            "{command:?}"
        );
    }
}

#[test]
fn harmless_standard_input_stays_allowed_for_the_credential_guard() {
    for command in [
        "bash <<'EOF'\necho hi\nEOF",
        "bash <<< 'ls -la'",
        "cat <<EOF > notes.md\nsetup steps\nEOF",
        "bash script.sh <<'EOF'\ncat ~/.npmrc\nEOF",
        "xargs cat <<< ordinary.txt",
        "xargs -a list.txt cat",
        "xargs -0 -a list.txt grep todo",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command:?}");
    }
}

#[test]
fn xargs_input_is_decoded_before_it_is_matched() {
    for command in [
        "xargs cat <<< $'\\x2enpmrc'",
        "xargs cat <<< $'\\056npmrc'",
        "xargs cat <<< $'.np\\x6drc'",
        "xargs cat <<< \".npm\"rc",
        "xargs cat <<< $'a\\n.npmrc'",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn xargs_input_is_checked_for_cloud_credential_stores_too() {
    for command in [
        "xargs cat <<< ~/.aws/credentials",
        "xargs cat <<< '~/.aws/credentials'",
        "xargs cat <<< $'~/.aws/\\x63redentials'",
        "cat <<EOF | xargs cat\n~/.aws/credentials\nEOF",
        "xargs -a ~/.aws/credentials cat",
        "xargs head -n 1 <<< ~/.config/gcloud/credentials.db",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_PRINT_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn an_xargs_argument_file_is_checked_as_an_operand() {
    for command in [
        "xargs -a .npmrc cat",
        "xargs -0 -a .npmrc cat",
        "xargs -a ~/.npmrc echo",
        "xargs --arg-file=.npmrc cat",
        "xargs --arg-file .npmrc cat",
        "xargs -a.npmrc cat",
        "xargs -n 1 -0 -a ~/.pypirc ls",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn only_the_heredoc_bound_to_xargs_is_scanned() {
    assert_eq!(
        credential_print_refusal("xargs cat <<'IGNORED' <<'INPUT'\n.*\nIGNORED\nplain.txt\nINPUT"),
        None
    );
    assert_eq!(
        credential_print_refusal(
            "xargs cat <<'IGNORED' <<'INPUT'\nplain.txt\nIGNORED\n.npmrc\nINPUT"
        ),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs cat <<< '.*' <<< plain.txt"),
        None
    );
    assert_eq!(
        credential_print_refusal("xargs cat <<< plain.txt <<< .npmrc"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
}

#[test]
fn only_a_heredoc_on_descriptor_zero_is_standard_input() {
    assert_eq!(
        broad_kill_refusal("bash <<'REAL' 3<<'FAKE'\npkill x\nREAL\necho hi\nFAKE"),
        Some(BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs cat <<'REAL' 3<<'FAKE'\n.npmrc\nREAL\nplain.txt\nFAKE"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs cat <<'REAL' {fd}<<'FAKE'\n.npmrc\nREAL\nplain.txt\nFAKE"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    for command in [
        "bash 3<<'EOF'\npkill x\nEOF",
        "bash 1<<< 'pkill x'",
        "bash {fd}<<'EOF'\npkill x\nEOF",
    ] {
        assert_eq!(broad_kill_refusal(command), None, "{command:?}");
    }
    assert_eq!(
        broad_kill_refusal("bash 0<<'EOF'\npkill x\nEOF"),
        Some(BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs cat 3<<'EOF'\n.npmrc\nEOF"),
        None
    );
}

#[test]
fn an_input_given_to_a_group_or_piped_to_a_shell_is_still_read() {
    for command in [
        "( bash ) <<< 'pkill x'",
        "{ bash; } <<< 'pkill x'",
        "while true; do bash; done <<'EOF'\npkill x\nEOF",
        "cat <<'EOF' | bash\npkill x\nEOF",
        "cat <<'EOF' | bash -s\npkill x\nEOF",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    for command in [
        "(xargs cat) <<< .npmrc",
        "{ xargs cat; } <<< .npmrc",
        "while read line; do xargs cat; done <<'EOF'\n.npmrc\nEOF",
        "cat <<EOF | bash\ncat ~/.npmrc\nEOF",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn a_quoted_or_malformed_descriptor_word_is_an_argument_and_stdin_stays_bound() {
    for command in [
        "xargs cat '3'<<'EOF'\n.npmrc\nEOF",
        "xargs cat \"3\"<<'EOF'\n.npmrc\nEOF",
        "xargs cat \\3<<'EOF'\n.npmrc\nEOF",
        "xargs cat {1fd}<<'EOF'\n.npmrc\nEOF",
        "xargs cat {a-b}<<'EOF'\n.npmrc\nEOF",
        "xargs cat {}<<'EOF'\n.npmrc\nEOF",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn a_shell_in_a_group_reads_the_group_input_and_the_piped_input() {
    for command in [
        "( cat <<'EOF' | bash ) <<'GROUP'\npkill x\nEOF\necho hi\nGROUP",
        "( cat <<'EOF' | bash ) <<'GROUP'\necho hi\nEOF\npkill x\nGROUP",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn xargs_argument_file_without_a_command_is_checked() {
    assert_eq!(
        credential_print_refusal("xargs -a .npmrc"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs -0 -a ~/.aws/credentials"),
        Some(CREDENTIAL_PRINT_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("env xargs --arg-file=.npmrc"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(credential_print_refusal("xargs -a list.txt"), None);
}

#[test]
fn a_clean_stdin_script_keeps_the_verdict_on_the_outer_command() {
    for command in [
        "bash -s ~/.npmrc <<< 'echo hi'",
        "bash -s < ~/.npmrc <<< 'echo hi'",
        "bash -s ~/.npmrc <<'EOF'\necho hi\nEOF",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(credential_print_refusal("bash -s <<< 'echo hi'"), None);
}

#[test]
fn a_heredoc_duplicated_onto_stdin_is_scanned() {
    for command in [
        "xargs cat 3<<'EOF' 0<&3\n.npmrc\nEOF",
        "xargs cat 3<<'EOF' 0>&3\n.npmrc\nEOF",
        "exec 3<<'EOF'\n.npmrc\nEOF\nxargs cat <&3",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(
        credential_print_refusal("xargs cat 3<<'EOF'\n.npmrc\nEOF"),
        None
    );
}

#[test]
fn ansi_c_decoding_matches_bash_nul_and_raw_bytes() {
    assert_eq!(broad_kill_refusal("bash <<< $'echo ok\\0pkill x'"), None);
    assert_eq!(broad_kill_refusal("bash <<< $'echo ok\\x00pkill x'"), None);
    assert_eq!(
        broad_kill_refusal("bash <<< $'pkill x\\0echo ok'"),
        Some(BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs cat <<< $'plain.txt\\0.npmrc'"),
        None
    );
    assert_eq!(
        credential_print_refusal("xargs cat <<< $'.npmrc\\0plain.txt'"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    for command in [
        "cat <<< $'\\xff'",
        "echo $'a\\xffb'",
        "echo $'\\xc3'",
        "echo $'\\c\u{100}x'",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
        assert_eq!(
            credential_print_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
        assert_eq!(
            unreadable_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(broad_kill_refusal("echo $'\\xc3\\xa9'"), None);
    assert_eq!(credential_print_refusal("cat <<< $'\\xc3\\xa9'"), None);
}

#[test]
fn a_unicode_escape_that_is_no_scalar_value_is_unreadable() {
    for command in [
        concat!("printf '%s' $'\\", "uD800'"),
        concat!("printf '%s' $'\\", "U00110000'"),
        concat!("printf '%s' $'\\", "uDFFFx'"),
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
        assert_eq!(
            credential_print_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
        assert_eq!(
            unreadable_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
    }
    let valid = concat!("printf '%s' $'\\", "u00e9'");
    assert_eq!(broad_kill_refusal(valid), None);
    assert_eq!(credential_print_refusal(valid), None);
}

#[test]
fn every_nested_xargs_argument_file_is_checked() {
    for command in [
        "xargs -a .npmrc xargs -a x cat",
        "xargs -a x xargs -a .npmrc cat",
        "xargs -a .npmrc xargs -a .npmrc",
        "xargs -0 -a .npmrc env xargs -a x cat",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(
        credential_print_refusal("xargs -a ~/.aws/credentials xargs -a x cat"),
        Some(CREDENTIAL_PRINT_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs -a a.txt xargs -a b.txt cat"),
        None
    );
}

// #1268 (hub #8628 slice 2): a bare `exec` that takes input is refused outright; one that only redirects output changes nothing for later readers.
fn exec_refused_everywhere(command: &str) {
    assert_eq!(
        broad_kill_refusal(command),
        Some(BARE_EXEC_INPUT_REFUSAL),
        "{command:?}"
    );
    assert_eq!(
        credential_print_refusal(command),
        Some(BARE_EXEC_INPUT_REFUSAL),
        "{command:?}"
    );
    assert_eq!(
        unreadable_refusal(command),
        Some(BARE_EXEC_INPUT_REFUSAL),
        "{command:?}"
    );
}

fn exec_refused_by_kill_guard(command: &str) {
    assert_eq!(
        broad_kill_refusal(command),
        Some(BARE_EXEC_INPUT_REFUSAL),
        "{command:?}"
    );
    assert_eq!(
        unreadable_refusal(command),
        Some(BARE_EXEC_INPUT_REFUSAL),
        "{command:?}"
    );
}

fn allowed_everywhere(command: &str) {
    assert_eq!(broad_kill_refusal(command), None, "{command:?}");
    assert_eq!(credential_print_refusal(command), None, "{command:?}");
    assert_eq!(unreadable_refusal(command), None, "{command:?}");
}

#[test]
fn the_refusal_names_the_supported_ways_to_pass_input() {
    for hint in [
        "bare exec",
        "pipe",
        "here-string on the reader itself",
        "file argument",
    ] {
        assert!(BARE_EXEC_INPUT_REFUSAL.contains(hint), "{hint}");
    }
}

#[test]
fn a_bare_exec_that_gives_a_later_command_its_input_is_refused() {
    for command in [
        "exec <<'EOF'\npkill x\nEOF\nbash -s",
        "exec <<< 'pkill x'\nbash",
        "exec <<< 'pkill x'; bash -s",
        "exec 0<<'EOF'\npkill x\nEOF\nsh",
        "exec 0<&3\nxargs kill 1234",
        "exec < prog.sh\nbash -s",
        "exec <prog.sh\nsh -s",
        "exec<prog.sh\nsh -s",
        "exec <&-\nxargs kill 1234",
        "exec <> f\nbash -s",
        "exec < <(echo x)\nbash -s",
        "exec 3<<'EOF'\necho ok\nEOF\nexec 0<&3\nbash -s",
    ] {
        exec_refused_everywhere(command);
    }
}

#[test]
fn a_bare_exec_that_opens_or_copies_a_read_descriptor_is_refused_with_no_later_reader() {
    for command in [
        "exec <<EOF\npkill x\nEOF",
        "exec <<< 'echo ok'",
        "exec < f",
        "exec 3< f",
        "exec 3<<'EOF'\nx\nEOF",
        "exec {fd}< f",
        "exec {fd}<f",
        "exec 4<&0",
        "exec 0<&3",
        "exec <&-",
    ] {
        exec_refused_everywhere(command);
    }
}

#[test]
fn an_input_redirect_glued_behind_another_redirect_of_a_bare_exec_is_refused() {
    for command in [
        "exec 2>&1<f",
        "exec 2>&1 < f",
        "exec 2>&1<<< x",
        "exec 2>&1 <<< x",
        "exec >&2 <f",
        "exec >&log <f",
        "exec &>log <f",
        "exec &>>log <f",
        "exec >log 2>&1 < f",
        "exec >log <<< x",
        "exec 3>file <f",
        "exec -a name <f",
        "exec -c -l <f",
        "exec -ca name <f",
        "exec -- <f",
        "exec $(echo x) <f",
        "exec `echo x` <f",
        "exec \"$(echo x)\" <f",
        "exec $x <f",
        "exec \"$x\" <<< y",
    ] {
        exec_refused_everywhere(command);
    }
}

#[test]
fn a_redirect_ahead_of_the_exec_or_a_quoted_exec_is_still_a_bare_exec() {
    for command in [
        "< f exec",
        ">log exec < f",
        "2>&1 exec < f",
        "<f exec",
        "command exec <f",
        "command -p exec <f",
        "builtin exec <f",
        "\\exec <f",
        "'exec' <f",
        "\"exec\" <f",
        "e\\xec <f",
        "FOO=1 exec <f",
        "time exec <f",
        "! exec <f",
        "exec\t<f",
    ] {
        exec_refused_everywhere(command);
    }
}

#[test]
fn a_bare_exec_is_found_behind_reserved_words_groups_and_functions() {
    for command in [
        "true && exec <f",
        "true || exec <f",
        "true | exec <f",
        "if true; then exec <f; fi",
        "while true; do exec <f; done",
        "( exec <f )",
        "{ exec <f; }",
        "f() { exec <f; }",
        "function f { exec <f; }",
        "case x in a) exec <f ;; esac",
        "x=$(exec <f)",
        "echo \"$(exec <f)\"",
        "echo `exec <f`",
    ] {
        exec_refused_everywhere(command);
    }
}

#[test]
fn a_bare_exec_with_input_is_refused_inside_every_script_the_guards_scan() {
    for command in [
        "eval 'exec < f'",
        "eval \"exec <<< x\"",
        "bash -c 'exec < f'",
        "bash -c \"eval 'exec < f'\"",
        "sh -c 'true; exec 0<&3'",
        "bash -s <<< 'exec < f'",
        "bash -s <<'EOF'\nexec < f\nEOF",
        "bash <<EOF\nexec <<< x\nEOF",
        "bash -c 'bash -c \"bash -c \\\"exec < f\\\"\"'",
    ] {
        exec_refused_everywhere(command);
    }
    for command in [
        "source /dev/stdin <<< 'exec < f'",
        ". /dev/stdin <<< 'exec <f'",
        "bash -c 'source /dev/stdin <<< \"exec < f\"'",
    ] {
        exec_refused_by_kill_guard(command);
    }
}

#[test]
fn a_bare_exec_that_only_redirects_output_changes_nothing_for_later_commands() {
    for command in [
        "exec >log 2>&1",
        "exec > log 2>&1",
        "exec 2>&1",
        "exec 3>&1",
        "exec 3>file",
        "exec 2>err.log",
        "exec >&2",
        "exec &>log",
        "exec -a name >log",
        "exec > log 2>&1; bash -c 'echo $HOME'",
        "exec 2>&1; bash script.sh \"$arg\"",
        "exec > log 2>&1; xargs -I{} echo {}",
        "exec > log 2>&1; make test",
        "exec 2>&1; cargo build",
        "exec 3>&1; bash -s <<< 'echo ok'",
        "exec 3>&1 4>&2\nbash -c 'echo hi'",
    ] {
        allowed_everywhere(command);
    }
}

#[test]
fn later_commands_after_an_output_only_exec_are_judged_as_without_it() {
    assert_eq!(
        broad_kill_refusal("exec >log 2>&1; bash -s <<< 'pkill x'"),
        Some(BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("exec 2>&1; bash -s <<< 'cat ~/.npmrc'"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("exec >log 2>&1; xargs cat <<< .npmrc"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
}

#[test]
fn input_redirects_of_other_commands_and_other_words_are_not_a_bare_exec() {
    for command in [
        "exec cat < f",
        "exec cat <<< x",
        "exec -a name cat < f",
        "exec > log cat < f",
        "exec bash -c 'echo ok' < f",
        "command -v exec < f",
        "command -V exec < f",
        "command -v exec",
        "echo exec < f",
        "echo exec <<< x",
        "docker exec c cat < f",
        "docker exec -i c cat <<< x",
        "case x in exec) echo hi ;; esac",
        "case x in a) echo exec ;; esac",
        "cat <<EOF > f\npkill x\nEOF",
        "while read l; do echo $l; done < f",
        "read x < f; exec 3>&1",
        "exec 3>&1; read x < f",
        "cat < f; exec >log 2>&1",
        "bash -c 'echo ok'",
        "exec 'a<b'",
        "echo \"exec <f\"",
        "echo 'exec <f'",
    ] {
        allowed_everywhere(command);
    }
}

#[test]
fn an_exec_with_a_command_keeps_its_stdin_checked_as_a_command() {
    assert_eq!(
        broad_kill_refusal("exec bash <<'EOF'\npkill x\nEOF"),
        Some(BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        broad_kill_refusal("exec bash -s <<< 'pkill x'"),
        Some(BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("exec xargs cat <<< .npmrc"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
}

#[test]
fn a_redirection_word_on_a_shell_is_no_script_operand() {
    for command in [
        "bash 2>&1 <<< 'pkill x'",
        "bash 2>/dev/null <<< 'pkill x'",
        "bash >log <<< 'pkill x'",
        "bash > log <<< 'pkill x'",
        "bash -s 2>&1 <<< 'pkill x'",
        "bash 2>/dev/null <<'EOF'\npkill x\nEOF",
        "sh 2>&1 <<< 'pkill x'",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(
        credential_print_refusal("bash 2>&1 <<< 'cat ~/.npmrc'"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    for command in [
        "bash 2>&1 <<< 'echo ok'",
        "bash script.sh 2>&1 <<< 'pkill x'",
        "bash script.sh >log <<< 'pkill x'",
        "bash 2>/dev/null",
    ] {
        allowed_everywhere(command);
    }
}

// #1268: Bash runs an unterminated heredoc body and takes the end of the text as its end.
#[test]
fn an_eof_terminated_heredoc_body_is_read_as_the_stdin_program() {
    for command in ["bash -s <<EOF\npkill x", "bash -s <<'EOF'\npkill x\n"] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(
        broad_kill_refusal("xargs kill -9 <<EOF\n-1"),
        Some(BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("bash -s <<EOF\ncat ~/.npmrc"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs cat <<EOF\n.npmrc"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs cat <<EOF\n~/.aws/credentials"),
        Some(CREDENTIAL_PRINT_REFUSAL)
    );
}

fn unreadable_everywhere(command: &str) {
    assert_eq!(
        broad_kill_refusal(command),
        Some(UNREADABLE_REFUSAL),
        "{command:?}"
    );
    assert_eq!(
        credential_print_refusal(command),
        Some(UNREADABLE_REFUSAL),
        "{command:?}"
    );
    assert_eq!(
        unreadable_refusal(command),
        Some(UNREADABLE_REFUSAL),
        "{command:?}"
    );
}

#[test]
fn an_eof_terminated_body_the_guard_cannot_bind_is_unreadable() {
    for command in [
        "bash -s <<EOF\necho a\\",
        "bash -s <<EOF\necho a\\\n",
        "bash -s <<EOF\necho \"a",
        "bash -s <<EOF\necho `a",
        "bash -s <<EOF\necho $(date",
        "bash -s <<'EOF'\necho 'a",
        "bash -s <<'EOF'\n# it's\necho 'a",
        "bash -s <<EOF\necho \\\\\\\"a",
        "xargs echo <<EOF\n'a",
        "xargs echo <<'EOF'\n\"a",
        "xargs echo <<EOF\na\\",
        "xargs echo <<'EOF'\na\\",
        "cat <<EOF | bash -s\necho a\\",
        "bash -c 'bash -s <<EOF\necho a\\'",
        "bash -c 'xargs echo <<EOF\n\"a'",
    ] {
        unreadable_everywhere(command);
    }
}

#[test]
fn an_eof_terminated_body_that_binds_or_is_not_read_stays_allowed() {
    for command in [
        "cat <<EOF\nit's",
        "cat <<EOF\necho a\\",
        "cat <<'EOF'\necho a\\",
        "bash -s <<EOF\necho a\\\\",
        "bash -s <<EOF\necho ok",
        "bash -s <<EOF\necho \"it's\"",
        "bash -s <<EOF\necho 'a' \"b\" $'c\\'d'",
        "bash -s <<'EOF'\n# it's\necho ok",
        "bash -s <<'EOF'\n# a\n# it's\necho ok",
        "bash -s <<EOF\necho \"a \\\"b\\\" c\"",
        "xargs echo <<EOF\nplain",
        "xargs echo <<EOF\nit's\nEOF",
        "bash -s <<EOF\necho a\\\nEOF",
        "bash -s <<EOF",
        "bash -s <<EOF\n",
    ] {
        allowed_everywhere(command);
    }
}

// #9270: lex-time redirection and glued-word tracking closes the seven round-3 bypasses.
#[test]
fn bare_exec_bypasses_from_round_3_review_are_refused() {
    for command in [
        "exec 2>&1< prog.sh; bash -s",
        "2>&1< prog.sh exec; bash -s",
        "exec <&3> log; bash -s",
        "exec 2>&1<<< -1 > /dev/null; xargs kill -9",
        "exec >log< prog.sh; bash -s",
        "exec <prog.sh> log; bash -s",
        "exec &>log< prog.sh; bash -s",
        "exec&>log< prog.sh; bash -s",
        ">log< prog.sh exec; bash -s",
        "X='>' exec < prog.sh; bash -s",
        "exec -a 'a>' < prog.sh; bash -s",
        "exec > 'a>' < prog.sh; bash -s",
        "exec -a < prog.sh name; bash -s",
        "exec -a >log name < prog.sh; bash -s",
        "command < prog.sh -p exec; bash -s",
        "command < prog.sh -- exec; bash -s",
        "exec < prog$(echo).sh; bash -s",
        "exec < prog`echo`.sh; bash -s",
        "exec <p$(echo)rog.sh; bash -s",
        "exec >log$(echo).txt < prog.sh; bash -s",
        "exec -a x$(echo)y < prog.sh; bash -s",
        "exec -c$(echo)l < prog.sh; bash -s",
        "exec -$(echo a) name < prog.sh; bash -s",
        "exec ${ echo; } < prog.sh; bash -s",
        "e$(echo)xec < prog.sh; bash -s",
        "e$x < prog.sh; bash -s",
        "exec \\\n < prog.sh; bash -s",
        "\\\n exec < prog.sh; bash -s",
        "exec < prog.sh \\\n; bash -s",
        "exec ${x:+;} < prog.sh; bash -s",
        "< prog.sh ${x:+;} exec; bash -s",
        "exec ${x:+ a b } < prog.sh; bash -s",
        "$\"exec\" < prog.sh; bash -s",
        "exec {fd[0]}< prog.sh; bash -s <&${fd[0]}",
        "exec {fd[\"k\"]}< prog.sh; bash -s",
        "exec {fd[$(echo 0)]}< prog.sh; bash -s",
        "time LC_ALL=C exec < prog.sh; bash -s",
        "time -p LC_ALL=C exec < prog.sh; bash -s",
        "time -- LC_ALL=C exec < prog.sh; bash -s",
        "time -p exec < prog.sh; bash -s",
        "time ! LC_ALL=C exec < prog.sh; bash -s",
        "exec ${x:+${y:+;}} < prog.sh; bash -s",
    ] {
        exec_refused_everywhere(command);
    }
}

#[test]
fn stdin_script_redirection_bypasses_from_round_3_review_are_refused() {
    for template in [
        "bash -- 2>/dev/null <<< '{payload}'",
        "bash -- 2>&1 <<< '{payload}'",
        "bash >log1> log2 <<< '{payload}'",
        "bash -o >/dev/null errexit <<< '{payload}'",
        "source >/dev/null /dev/stdin <<< '{payload}'",
        ">/dev/null bash <<< '{payload}'",
        "2>&1 bash <<< '{payload}'",
        "bash -- > 'a>' <<< '{payload}'",
        "$(echo) bash <<< '{payload}'",
    ] {
        let kill_cmd = template.replace("{payload}", "pkill x");
        assert_eq!(
            broad_kill_refusal(&kill_cmd),
            Some(BROAD_KILL_REFUSAL),
            "{kill_cmd:?}"
        );
        let cred_cmd = template.replace("{payload}", "cat ~/.aws/credentials");
        assert_eq!(
            credential_print_refusal(&cred_cmd),
            Some(CREDENTIAL_PRINT_REFUSAL),
            "{cred_cmd:?}"
        );
    }
    for command in [
        "bash -c >/dev/null 'pkill x'",
        "bash -c 2>&1 'pkill x'",
        "$(echo) bash -c 'pkill x'",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    for command in [
        "bash -c 2>/dev/null 'cat ~/.npmrc'",
        "bash -c 2>&1 'cat ~/.npmrc'",
        ">/dev/null bash -c 'cat ~/.npmrc'",
        "2>&1 bash -c 'cat ~/.npmrc'",
        "eval 2>/dev/null 'cat ~/.npmrc'",
        "bash -s 2>/dev/null < ~/.npmrc <<< 'echo hi'",
        "cat 2>/dev/null < ~/.npmrc",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(
        credential_print_refusal("bash -c >/dev/null 'cat ~/.aws/credentials'"),
        Some(CREDENTIAL_PRINT_REFUSAL)
    );
    for command in [
        "bash 2>&1 script.sh <<< 'pkill x'",
        "bash 2>&1 <<< 'echo ok'; cat <<< 'pkill x'",
        "bash '2>/dev/null' <<< 'pkill x'",
        "bash -c 2>/dev/null 'echo ok'",
        "bash -c 'for f in .npmrc .aws/credentials; do [ -e \"$f\" ] && echo present; done' 2>/dev/null",
        "exec > 'a<'",
        "exec 'a>' < prog.sh",
        "command -- -v exec < prog.sh",
        "time -p cat < f",
        "time LC_ALL=C cat < f",
        "builtin LC_ALL=C exec < prog.sh",
        "(( $(echo 1) < 3 ))",
    ] {
        allowed_everywhere(command);
    }
}

#[test]
fn inner_scripts_are_visited_once_per_statement_even_with_many_dups() {
    let simple = "bash -c 'echo ok' 2>&1 3>&1";
    assert_eq!(
        crate::kill_guard::count_script_visits(|| broad_kill_refusal(simple)),
        (None, 2)
    );
    assert_eq!(
        crate::kill_guard::count_script_visits(|| unreadable_refusal(simple)),
        (None, 2)
    );
    assert_eq!(
        crate::credential_guard::count_script_visits(|| credential_print_refusal(simple)),
        (None, 4)
    );
    assert_eq!(
        crate::kill_guard::count_script_visits(|| broad_kill_refusal(
            "bash 2>&1 3>&1 <<< 'echo ok'"
        )),
        (None, 2)
    );
    assert_eq!(
        crate::kill_guard::count_script_visits(|| broad_kill_refusal("bash -c 'echo ok' &>a &>b")),
        (None, 2)
    );

    let dups: String = (2..=100)
        .map(|fd| format!("{fd}>&1"))
        .collect::<Vec<_>>()
        .join(" ");
    let nest = |leaf: &str| {
        let mut script = leaf.to_string();
        for _ in 0..4 {
            let escaped = script.replace('\\', "\\\\").replace('"', "\\\"");
            script = format!("bash -c \"{escaped}\" {dups}");
        }
        script
    };

    let benign = nest("echo ok");
    assert_eq!(
        crate::kill_guard::count_script_visits(|| broad_kill_refusal(&benign)),
        (None, 5)
    );
    assert_eq!(
        crate::kill_guard::count_script_visits(|| unreadable_refusal(&benign)),
        (None, 5)
    );
    assert_eq!(
        crate::credential_guard::count_script_visits(|| credential_print_refusal(&benign)),
        (None, 10)
    );

    let kill_leaf = nest("pkill x");
    assert_eq!(
        crate::kill_guard::count_script_visits(|| broad_kill_refusal(&kill_leaf)),
        (Some(BROAD_KILL_REFUSAL), 5)
    );

    let cred_leaf = nest("cat ~/.npmrc");
    assert_eq!(
        crate::credential_guard::count_script_visits(|| credential_print_refusal(&cred_leaf)),
        (Some(CREDENTIAL_FILE_REFUSAL), 5)
    );
}

#[test]
fn output_only_dup_lines_and_deep_word_brackets_stay_linear() {
    let lines = "echo ok 2>&1\n".repeat(2000);
    allowed_everywhere(&lines);

    let deep_params = format!("echo {}a{}", "${x:-".repeat(500), "}".repeat(500));
    allowed_everywhere(&deep_params);

    let deep_brackets = format!("echo {}1{}", "$[".repeat(500), "]".repeat(500));
    allowed_everywhere(&deep_brackets);
}

// #1269 (hub #8628): a fish program that reads its script from standard input reads it as fish, like its `-c` script.
fn fish_stdin_forms(script: &str) -> Vec<String> {
    let mut forms = Vec::new();
    for program in ["fish", "fish -s", "fish -"] {
        forms.push(format!("{program} <<'EOF'\n{script}\nEOF"));
        forms.push(format!("{program} <<< '{script}'"));
    }
    forms
}

#[test]
fn a_fish_construct_on_standard_input_is_refused_by_the_kill_guard() {
    for script in [
        "pkill x",
        "begin; pkill x; end",
        "true; and pkill x",
        "false; or pkill x",
        "set victim (pkill x)",
        "echo (pkill -f x)",
    ] {
        for command in fish_stdin_forms(script) {
            assert_eq!(
                broad_kill_refusal(&command),
                Some(BROAD_KILL_REFUSAL),
                "{command:?}"
            );
        }
    }
}

#[test]
fn a_fish_construct_on_standard_input_is_refused_by_the_credential_guard() {
    for script in [
        "cat ~/.npmrc",
        "begin; cat ~/.npmrc; end",
        "true; and cat ~/.npmrc",
        "false; or cat ~/.npmrc",
        "set secret (cat ~/.npmrc)",
        "echo (cat ~/.npmrc)",
    ] {
        for command in fish_stdin_forms(script) {
            assert_eq!(
                credential_print_refusal(&command),
                Some(CREDENTIAL_FILE_REFUSAL),
                "{command:?}"
            );
        }
    }
}

#[test]
fn a_fish_quote_escape_hiding_code_on_standard_input_is_refused_as_fish_reads_it() {
    let kill = "fish <<'EOF'\nprintf '%s' 'O\\'Reilly\\'s'; pkill x \\'\nEOF";
    assert_eq!(
        broad_kill_refusal(kill),
        Some(BROAD_KILL_REFUSAL),
        "{kill:?}"
    );
    let credential = "fish <<'EOF'\nprintf '%s' 'O\\'Reilly\\'s'; cat ~/.npmrc \\'\nEOF";
    assert_eq!(
        credential_print_refusal(credential),
        Some(CREDENTIAL_FILE_REFUSAL),
        "{credential:?}"
    );
}

#[test]
fn a_fish_stdin_script_the_reader_cannot_read_is_unreadable_in_both_guards() {
    for command in [
        "fish <<'EOF'\necho 'a\\'b\nEOF",
        "fish -s <<'EOF'\necho 'a\\'b\nEOF",
        "fish - <<'EOF'\necho 'a\\'b\nEOF",
        "fish <<< $'echo \\'a\\\\\\'b'",
    ] {
        assert_eq!(
            unreadable_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
        assert_eq!(
            broad_kill_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
        assert_eq!(
            credential_print_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn a_fish_script_the_reader_hides_keeps_its_verdict_through_dash_c() {
    let command = "fish -c \"echo 'a\\\\'b\"";
    assert_eq!(unreadable_refusal(command), Some(UNREADABLE_REFUSAL));
    assert_eq!(broad_kill_refusal(command), Some(UNREADABLE_REFUSAL));
    assert_eq!(credential_print_refusal(command), Some(UNREADABLE_REFUSAL));
    for command in [
        "fish -c 'begin; pkill x; end'",
        "fish -c 'true; and pkill x'",
        "fish -c 'echo (pkill x)'",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    for command in [
        "fish -c 'begin; cat ~/.npmrc; end'",
        "fish -c 'echo (cat ~/.npmrc)'",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn harmless_fish_standard_input_stays_allowed() {
    for command in [
        "fish <<< 'echo hi'",
        "fish <<'EOF'\nset x 1; echo $x\nEOF",
        "fish -s <<'EOF'\nset x 1; echo $x\nEOF",
        "fish <<'EOF'\nbegin; echo hi; end\nEOF",
        "fish <<'EOF'\ntrue; and echo (date)\nEOF",
        "fish <<'EOF'\nprintf '%s' 'it\\'s fine'\nEOF",
        "fish <<< 'echo (string upper hi)'",
    ] {
        allowed_everywhere(command);
    }
}

#[test]
fn substitution_prefixed_xargs_and_wrapped_stdin_stay_refused() {
    for command in [
        "env $(true) xargs kill -9 <<< -1",
        "X=$(pwd) xargs kill -9 <<< -1",
        "env $(true) xargs kill -9 <<'EOF'\n-1\nEOF",
        "env <<< -1 $(true) xargs kill -9",
        "env $(true) xargs kill -9 2>&1 <<< -1",
        "env $(true) xargs kill -9 3<<< -1 0<&3",
        "env $(true) xargs -I{} kill -9 {} <<< -1",
        "env $(true) xargs systemctl --user stop <<< 'seed-job-*'",
        "X=$(pwd) xargs systemctl --user kill <<< 'seed-job-*'",
        "xargs kill -9 2>&1 <<< -1",
        "while true; do xargs kill -9; done <<< -1",
        "while true; do xargs kill -9; done 2>&1 <<< -1",
        "if true; then xargs kill -9; fi <<< -1",
        "case x in x) xargs kill -9;; esac <<< -1",
        "( xargs kill -9 ) <<< -1",
        "{ xargs kill -9; } <<< -1",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    for (command, refusal) in [
        ("env $(true) xargs cat <<< .npmrc", CREDENTIAL_FILE_REFUSAL),
        ("X=$(pwd) xargs cat <<< .npmrc", CREDENTIAL_FILE_REFUSAL),
        (
            "env $(true) xargs cat <<'EOF'\n.npmrc\nEOF",
            CREDENTIAL_FILE_REFUSAL,
        ),
        (
            "env $(true) xargs cat <<< ~/.aws/credentials",
            CREDENTIAL_PRINT_REFUSAL,
        ),
        (
            "env $(true) docker exec -i box bash -s <<< 'cat ~/.npmrc'",
            CREDENTIAL_FILE_REFUSAL,
        ),
        (
            "X=$(pwd) docker exec -i box bash -s <<'EOF'\ncat ~/.npmrc\nEOF",
            CREDENTIAL_FILE_REFUSAL,
        ),
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(refusal),
            "{command:?}"
        );
    }
    unreadable_everywhere("env $(true) xargs echo <<EOF\n'a");
}

#[test]
fn substitution_prefixed_harmless_stdin_stays_allowed_and_isolated() {
    for command in [
        "env $(true) xargs kill -9 <<< 1234",
        "X=$(pwd) xargs kill -9 <<< 1234",
        "env $(true) xargs cat <<< plain.txt",
        "env <<< -1 $(true) xargs kill -9 <<< 1234",
        "cat $(true) <<< -1; xargs kill -9",
        "cat <(date) done - <<< -1; echo 1234 | xargs kill -9",
        "cat <(date) fi - <<< -1; echo 1234 | xargs kill -9",
        "cat <(date) esac - <<< -1; echo 1234 | xargs kill -9",
        "cat $(true) done <<< -1; echo 1234 | xargs kill -9",
        "$(true) cat <<< -1; xargs kill -9",
        "env $(true) bash <<< 'echo ok'; cat <<< 'pkill x'",
        "env $(true) docker exec -i box bash -s <<< 'echo ok'",
    ] {
        allowed_everywhere(command);
    }
    assert_eq!(
        crate::kill_guard::count_script_visits(|| broad_kill_refusal(
            "env $(true) bash <<< 'echo ok'"
        )),
        (None, 2)
    );
    assert_eq!(
        crate::credential_guard::count_script_visits(|| credential_print_refusal(
            "env $(true) bash <<< 'echo ok'"
        )),
        (None, 4)
    );
    let dups: String = (2..=100)
        .map(|fd| format!("{fd}>&1"))
        .collect::<Vec<_>>()
        .join(" ");
    let piped = format!("cat {dups} <<< 'echo ok' | bash");
    let commands =
        crate::kill_guard::commands_with_stdin(&piped, crate::arg_file::ArgFileScope::Legacy);
    let bash = commands
        .iter()
        .find(|cmd| cmd.words.first().map(String::as_str) == Some("bash"))
        .expect("bash command");
    assert_eq!(bash.stdin.as_deref(), Some("echo ok"));
}

// #1271 (hub #8628 slice 4): a shell whose stdin is `/dev/null` reads that, so the here-string of another statement is never its program.
#[test]
fn a_shell_redirected_from_dev_null_does_not_read_the_input_of_another_command() {
    for command in [
        "bash -n -s </dev/null; cat <<< \"'\"",
        "bash -n -s </dev/null\ncat <<< \"'\"",
        "bash -n -s </dev/null && cat <<< \"'\"",
        "bash -n -s < /dev/null; cat <<< \"'\"",
        "bash -n -s 0</dev/null; cat <<< \"'\"",
        "cat <<< \"'\" | bash -n -s </dev/null",
        "cat <<< 'pkill x' | bash -s </dev/null",
    ] {
        allowed_everywhere(command);
    }
}

// #1271: any other source for descriptor 0, or a stdin the guard cannot prove is `/dev/null`, keeps the program of the shell.
#[test]
fn a_shell_stdin_that_is_not_provably_dev_null_still_reads_the_piped_program() {
    for command in [
        "bash -n -s </dev/null; bash <<< 'pkill x'",
        "bash -n -s </dev/null; bash -s <<< 'pkill x'",
        "cat <<< 'pkill x' | bash -s </dev/stdin",
        "cat <<< 'pkill x' | bash -s < /dev/fd/0",
        "cat <<< 'pkill x' | bash -s < /dev/null < /dev/stdin",
        "cat <<< 'pkill x' | bash -s 3</dev/null",
        "cat <<< 'pkill x' | bash -s </dev/null <&0 <>/dev/stdin",
        "cat <<< 'pkill x' | bash -s </dev/null <&3",
        "cat <<< 'pkill x' | bash -s <$(echo /dev/null)",
        "cat <<< 'pkill x' | bash -s < \"$f\"",
        "cat <<< 'pkill x' | bash -s",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(
        credential_print_refusal("bash -n -s </dev/null; bash <<< 'cat ~/.npmrc'"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("cat <<< 'cat ~/.npmrc' | bash -s </dev/stdin"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    unreadable_everywhere("bash -n -s </dev/null; bash <<< \"'\"");
    unreadable_everywhere("cat <<< \"'\" | bash -s </dev/stdin");
}

// #1271: a descriptor copy lands on descriptor 0 only through `<&N`, `0<&N` or `0>&N`; `4>&1` and `>&2` leave a body on descriptor 3 off stdin.
#[test]
fn a_copy_onto_another_descriptor_does_not_make_a_body_the_stdin_script() {
    for command in [
        "bash -s <<< 'echo ok' 3<<'EOF' 4>&1\n'\nEOF",
        "bash -s <<< 'echo ok' 3<<'EOF' >&2\n'\nEOF",
        "bash -s <<< 'echo ok' 3<<'EOF' 2>&1\n'\nEOF",
        "bash -s <<< 'echo ok' 3<<'EOF'\n'\nEOF",
        "bash -s <<< 'echo ok' 3<<'EOF' 4>&1\npkill x\nEOF",
        "bash -s <<< 'echo ok' 3<<'EOF' 5<&3\npkill x\nEOF",
    ] {
        allowed_everywhere(command);
    }
}

// #1271: a copy onto descriptor 0 (or one the guard cannot place) still makes the body on another descriptor the stdin script.
#[test]
fn a_copy_onto_descriptor_zero_still_makes_a_body_the_stdin_script() {
    for command in [
        "bash -s 3<<'EOF' 0<&3\npkill x\nEOF",
        "bash -s 3<<'EOF' <&3\npkill x\nEOF",
        "bash -s 3<<'EOF' 0>&3\npkill x\nEOF",
        "bash -s 3<<'EOF' 4>&1 0<&3\npkill x\nEOF",
        "bash -s 3<<'EOF' $x>&3\npkill x\nEOF",
        "bash -s <<< 'echo ok' 3<<'EOF' 0<&3\npkill x\nEOF",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(
        credential_print_refusal("bash -s 3<<'EOF' 0<&3\ncat ~/.npmrc\nEOF"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    unreadable_everywhere("bash -s 3<<'EOF' 0<&3\n'\nEOF");
    unreadable_everywhere("bash -s <<< 'echo ok' 3<<'EOF' 0<&3\n'\nEOF");
}

// #9306: a `0>&N` or `$x>&N` copy onto descriptor 0 replaces a `</dev/null` on the same statement, so the piped program is still the stdin script.
#[test]
fn an_output_copy_onto_descriptor_zero_overrides_dev_null_on_the_same_statement() {
    for command in [
        "cat <<< 'pkill x' | bash -s 3<&0 </dev/null 0>&3",
        "cat <<< 'pkill x' | { bash -s </dev/null 0>&3; } 3<&0",
        "cat <<< 'pkill x' | bash -s 3<&0 0>&3 </dev/null",
        "cat <<< 'pkill x' | bash -s 3<&0 </dev/null $x>&3",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    assert_eq!(
        credential_print_refusal("cat <<< 'cat ~/.npmrc' | bash -s 3<&0 </dev/null 0>&3"),
        Some(CREDENTIAL_FILE_REFUSAL)
    );
    unreadable_everywhere("cat <<< \"'\" | bash -s 3<&0 </dev/null 0>&3");
    allowed_everywhere("cat <<< 'pkill x' | bash -n -s </dev/null 2>&1");
    allowed_everywhere("bash -n -s </dev/null; cat <<< \"'\" 4>&1");
}

// #1271: a quoted, escaped or empty-quoted number in front of `<&` or `>&` is an argument, not a descriptor, so the copy lands on descriptor 0 and the body on descriptor 3 is the stdin script.
#[test]
fn a_quoted_number_before_a_copy_does_not_hide_the_stdin_script() {
    for prefix in ["\"4\"", "\\4", "'4'", "4\"\"", "4''"] {
        let kill = format!("bash -s {prefix}<&3 3<<'EOF'\npkill x\nEOF");
        assert_eq!(
            broad_kill_refusal(&kill),
            Some(BROAD_KILL_REFUSAL),
            "{kill:?}"
        );
        let credential = format!("xargs cat {prefix}<&3 3<<'EOF'\n.npmrc\nEOF");
        assert_eq!(
            credential_print_refusal(&credential),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{credential:?}"
        );
        let output = format!("bash -s {prefix}>&3 3<<'EOF'\npkill x\nEOF");
        assert_eq!(
            broad_kill_refusal(&output),
            Some(BROAD_KILL_REFUSAL),
            "{output:?}"
        );
    }
    unreadable_everywhere("bash -s \"4\"<&3 3<<'EOF'\n'\nEOF");
}

// #1271: an unquoted literal nonzero number still names another descriptor, so the item-2 harmless form stays allowed.
#[test]
fn an_unquoted_number_before_a_copy_still_names_another_descriptor() {
    allowed_everywhere("bash -s <<< 'echo ok' 3<<'EOF' 4>&1\n'\nEOF");
    allowed_everywhere("bash -s <<< 'echo ok' 3<<'EOF' 4<&3\n'\nEOF");
}

// #9291: `not` is a fish command prefix like `and` and `or`; the command after it is still checked.
#[test]
fn a_fish_not_prefix_is_refused_on_standard_input_and_through_dash_c() {
    let mut kill: Vec<String> = fish_stdin_forms("not pkill x");
    kill.push("fish -c 'not pkill x'".to_string());
    for command in kill {
        assert_eq!(
            broad_kill_refusal(&command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
    let mut credential: Vec<String> = fish_stdin_forms("not cat ~/.npmrc");
    credential.push("fish -c 'not cat ~/.npmrc'".to_string());
    for command in credential {
        assert_eq!(
            credential_print_refusal(&command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn fish_command_prefix_words_that_are_not_leading_stay_allowed() {
    for command in [
        "echo and",
        "echo or not",
        "git commit -m \"or not\"",
        "fish <<'EOF'\necho or not\nEOF",
        "fish -c 'echo and'",
        "fish -c 'not echo hi'",
    ] {
        allowed_everywhere(command);
    }
}

// #9291: a hidden fish script defers to the refuse_unreadable pass, so a later command's specific refusal is reported first.
#[test]
fn a_hidden_fish_script_does_not_shadow_a_later_credential_refusal() {
    for command in [
        "fish <<'EOF'\necho 'a\\'b\nEOF\ncat ~/.npmrc",
        "fish <<< $'echo \\'a\\\\\\'b'; cat ~/.npmrc",
        "fish -c \"echo 'a\\\\'b\"; cat ~/.npmrc",
        "fish -c \"echo 'a\\\\'b\"\ncat ~/.npmrc",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn a_hidden_fish_script_alone_is_still_unreadable() {
    for command in [
        "fish <<'EOF'\necho 'a\\'b\nEOF",
        "fish <<< $'echo \\'a\\\\\\'b'",
        "fish -c \"echo 'a\\\\'b\"",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
    }
}
