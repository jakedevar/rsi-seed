// #1307: a zsh script holding zsh-only expansion syntax that Bash lexing does not see is unreadable, on standard input and through `-c`, in both guards.

use crate::credential_guard::credential_print_refusal;
use crate::kill_guard::{UNREADABLE_REFUSAL, broad_kill_refusal};
use crate::zsh_script::{ZshReading, reading};

const HIDING: &[&str] = &[
    "echo =(pkill x)",
    "diff =(cat a) =(cat b)",
    "print ${(e)x}",
    "print ${(P)name}",
    "print ${(j:,:)arr}",
    "ls *(e:\"cat ~/.npmrc\":)",
    "ls *(e:'pkill x':)",
    "ls *(+func)",
    "ls *.log(.+func)",
    "ls **/*(#qe:cmd:)",
    "ls *(#q.)",
    "print $~pattern",
    "print ${~pattern}",
    "ls *(e,pkill x,)",
    "ls *(e{pkill x})",
    "ls *(e[pkill x])",
    "ls *(e<pkill x>)",
    "ls *(.e#pkill x#)",
    "noglob pkill x",
    "nocorrect pkill x",
    "repeat 3 pkill x",
    "repeat 3 cat ~/.npmrc",
    "echo hi; noglob pkill x",
    "true && nocorrect pkill x",
    "false || repeat 2 pkill x",
    "echo a | noglob cat ~/.npmrc",
    "{ noglob pkill x; }",
    "(repeat 2 pkill x)",
    "echo a\nnoglob pkill x",
    "if true; then noglob pkill x; fi",
    "for i in 1; do repeat 2 pkill x; done",
    "if false; then :; else nocorrect pkill x; fi",
];

fn zsh_forms(script: &str) -> Vec<String> {
    let mut forms = vec![
        format!("zsh <<'EOF'\n{script}\nEOF"),
        format!("zsh -s <<'EOF'\n{script}\nEOF"),
        format!("zsh - <<'EOF'\n{script}\nEOF"),
    ];
    if !script.contains('\'') {
        forms.push(format!("zsh <<< '{script}'"));
        forms.push(format!("zsh -c '{script}'"));
        forms.push(format!("/usr/bin/zsh -c '{script}'"));
        forms.push(format!("zsh -lc '{script}'"));
    }
    forms.push(format!("zsh -c \"{}\"", script.replace('"', "\\\"")));
    forms
}

fn assert_unreadable_in_both_guards(command: &str) {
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

#[test]
fn every_zsh_only_expansion_is_hidden_from_the_reader() {
    for script in HIDING {
        assert_eq!(reading(script), ZshReading::Hides, "{script:?}");
    }
}

#[test]
fn a_zsh_only_expansion_is_unreadable_on_standard_input_and_through_dash_c() {
    for script in HIDING {
        for command in zsh_forms(script) {
            assert_unreadable_in_both_guards(&command);
        }
    }
}

#[test]
fn a_hostile_zsh_expansion_is_refused_through_dash_c() {
    for command in [
        "zsh -c 'echo =(pkill x)'",
        "zsh -c 'print ${(e)x}'",
        "zsh -c 'ls *(e:\"cat ~/.npmrc\":)'",
        "zsh -c 'ls *(+func)'",
        "zsh <<'EOF'\necho =(pkill x)\nEOF",
    ] {
        assert_unreadable_in_both_guards(command);
    }
}

#[test]
fn a_zsh_expansion_nested_in_another_shell_is_still_unreadable() {
    for command in [
        "bash -c \"zsh -c 'echo =(pkill x)'\"",
        "sh -c 'zsh <<< \"print \\${(e)x}\"'",
    ] {
        assert_unreadable_in_both_guards(command);
    }
}

#[test]
fn harmless_zsh_stays_allowed() {
    for command in [
        "zsh -c 'echo hi'",
        "zsh -c 'ls *.txt'",
        "zsh -c 'echo $((1+2))'",
        "zsh -c 'f() { echo x; }; f'",
        "zsh -c 'echo ${x:-y}'",
        "zsh <<< 'echo ok'",
        "zsh <<'EOF'\nx=(a b c)\necho $x\nEOF",
        "zsh -c 'ls *(.)'",
        "zsh -c 'ls *(N)'",
        "zsh -c 'echo $(date)'",
        "zsh -c 'echo a=b'",
        "zsh -c 'echo repeat'",
        "zsh -c 'echo noglob'",
        "zsh -c 'echo nocorrect repeat'",
        "zsh -c 'ls *(om[1])'",
        "zsh -c 'arr=(e f); echo $arr'",
    ] {
        assert_eq!(broad_kill_refusal(command), None, "{command:?}");
        assert_eq!(credential_print_refusal(command), None, "{command:?}");
    }
}

#[test]
fn a_zsh_script_without_hiding_syntax_keeps_its_ordinary_verdict() {
    assert_eq!(
        broad_kill_refusal("zsh -c 'pkill x'"),
        Some(crate::kill_guard::BROAD_KILL_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("zsh -c 'cat ~/.npmrc'"),
        Some(crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL)
    );
}

#[test]
fn bash_and_fish_do_not_read_the_zsh_syntax_as_hidden() {
    for command in ["bash -c 'echo ${x:-y}'", "bash -c 'ls *.txt'"] {
        assert_eq!(broad_kill_refusal(command), None, "{command:?}");
    }
}

#[test]
fn everyday_zsh_with_parentheses_or_prose_stays_allowed() {
    for command in [
        "zsh -c 'ls *.(jpeg|png)'",
        "zsh -c 'ls src/(test|bench)/*.rs'",
        "zsh -c 'echo $((1+(2+3)))'",
        "zsh -c '(( x = 1 + (2 + 3) )); echo $x'",
        "zsh -c 'git commit -m \"fix(core): msg\"'",
        "zsh -c 'jq \"select(.name)\" data.json'",
        "zsh -c 'rg \"fn(self)\" src/'",
        "zsh -c 'python3 -c \"print(len(xs))\"'",
        "zsh -c 'awk \"{print length(line)}\" file'",
        "zsh -c 'echo \"step 1; repeat until ready\"'",
        "zsh -c 'echo \"then noglob later\"'",
        "zsh -c 'echo hi # repeat 3 later'",
        "zsh -c 'ls **/*'",
        "zsh -c 'ls *.rs'",
        "zsh -c 'print hi'",
        "zsh -c 'setopt extendedglob; ls *.rs'",
        "zsh <<'EOF'\n# note(see docs)\necho hi\nEOF",
        "zsh <<'EOF'\ncat <<'END'\nrepeat 3 until done\nEND\necho ok\nEOF",
        "zsh -c 'cat <<END\nnoglob is a modifier\nEND'",
    ] {
        assert_eq!(broad_kill_refusal(command), None, "{command:?}");
        assert_eq!(credential_print_refusal(command), None, "{command:?}");
    }
}

#[test]
fn quoting_tricks_do_not_hide_a_zsh_modifier_or_qualifier() {
    for script in [
        "echo \"$(noglob pkill x)\"",
        "echo \"`repeat 2 pkill x`\"",
        "echo $(ls *(+func))",
        "echo $'\\'' ; noglob pkill x",
        "echo \"a\"; noglob pkill x",
        "echo \"$((1+2))\"; repeat 2 pkill x",
        "cat <<EOF\nbody\nEOF\nnoglob pkill x",
        "cat <<EOF\n$(noglob pkill x)\nEOF",
        "echo hi # c\nnoglob pkill x",
        "ls *(e:\"cat ~/.npmrc\":)",
        "ls *(e|pkill x|)",
        "ls *(#qe:cmd:)",
        "echo a (noglob pkill x)",
    ] {
        assert_eq!(reading(script), ZshReading::Hides, "{script:?}");
    }
}

#[test]
fn a_hidden_xargs_zsh_script_defers_to_the_unreadable_pass() {
    assert_eq!(
        credential_print_refusal("xargs -I{} zsh -c '{}' <<< 'echo =(hi)'; cat ~/.npmrc"),
        Some(crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL)
    );
    assert_eq!(
        credential_print_refusal("xargs -I{} zsh -c '{}' <<< 'echo =(hi)'"),
        Some(UNREADABLE_REFUSAL)
    );
}

fn assert_allowed_in_both_guards(command: &str) {
    assert_eq!(broad_kill_refusal(command), None, "{command:?}");
    assert_eq!(credential_print_refusal(command), None, "{command:?}");
}

const ALTERNATIONS: &[&str] = &[
    "ls *.(vue|ts)",
    "ls *.(vue|ts|js)",
    "ls *.(exe|dll)",
    "ls *.(service|timer)",
    "ls *.(file|dir)",
    "ls src/(core|rolling)/*.rs",
    "ls *.(crate|lock|toml)",
    "ls *.(core|store|cli)",
    "ls *.(node|deno|bun)",
    "ls *.(exe|dll|so)",
];

#[test]
fn a_glob_alternation_with_a_branch_ending_in_e_is_allowed() {
    for script in ALTERNATIONS {
        assert_eq!(reading(script), ZshReading::AsWritten, "{script:?}");
        for command in zsh_forms(script) {
            assert_allowed_in_both_guards(&command);
        }
    }
}

#[test]
fn an_e_qualifier_with_every_delimiter_form_is_still_unreadable() {
    for script in [
        "ls *(e:\"cat ~/.npmrc\":)",
        "ls *(e,pkill x,)",
        "ls *(e{pkill x})",
        "ls *(e[pkill x])",
        "ls *(e<pkill x>)",
        "ls *(.e#pkill x#)",
        "ls **/*(#qe:cmd:)",
        "ls *(e|pkill x|)",
        "ls *(.e|pkill x|)",
        "ls *(N.e|pkill x|)",
        "ls *(om[1]e|pkill x|)",
        "ls *(xe|pkill x|)",
        "ls *(e|pkill x|:t)",
        "ls *(.e|pkill x|N)",
        "ls *(e|pkill x|e|pkill y|)",
        "ls *.log(e|cat ~/.npmrc|)",
    ] {
        assert_eq!(reading(script), ZshReading::Hides, "{script:?}");
        for command in zsh_forms(script) {
            assert_unreadable_in_both_guards(&command);
        }
    }
}

#[test]
fn an_e_qualifier_whose_string_holds_a_quoted_or_escaped_bar_is_still_unreadable() {
    for script in [
        "ls *(e:'pkill x|true':)",
        "ls *(e:\"cat ~/.npmrc|cat\":)",
        "ls *(e:pkill\\|true:)",
        "ls *(e{'a|b'})",
        "ls *(e:\"pkill x\\\"|true\":)",
        "ls *.log(.e:'cat ~/.npmrc|cat':)",
    ] {
        assert_eq!(reading(script), ZshReading::Hides, "{script:?}");
        for command in zsh_forms(script) {
            if script.contains('\\') && command.starts_with("zsh -c \"") {
                continue;
            }
            assert_unreadable_in_both_guards(&command);
        }
    }
}

#[test]
fn an_unquoted_bar_inside_an_e_string_is_an_alternation_like_zsh_reads_it() {
    for script in ["ls *(e:a|b:)", "ls *(e:'x':|y)"] {
        assert_eq!(reading(script), ZshReading::AsWritten, "{script:?}");
    }
}

const QUOTED_HEREDOC_BODY: &str = "cat <<DELIM\n# Notes\n```rust\nfn main(self) {\n    println!(\"hi\");\n}\n```\nuse `ls` and $(noglob pkill x) here\nDELIM\necho ok";

fn quoted_heredoc_commands(header: &str, delimiter: &str) -> Vec<String> {
    let script = QUOTED_HEREDOC_BODY
        .replace("<<DELIM", &format!("<<{header}"))
        .replace("DELIM", delimiter);
    let mut commands = vec![format!("zsh <<'EOF'\n{script}\nEOF")];
    if !script.contains('\'') {
        commands.push(format!("zsh -c '{script}'"));
    }
    commands
}

#[test]
fn a_quoted_heredoc_body_is_data_not_code() {
    for (header, delimiter) in [("'END'", "END"), ("\"END\"", "END"), ("\\END", "END")] {
        for command in quoted_heredoc_commands(header, delimiter) {
            assert_allowed_in_both_guards(&command);
        }
    }
    let script = QUOTED_HEREDOC_BODY
        .replace("<<DELIM", "<<'END'")
        .replace("DELIM", "END");
    assert_eq!(reading(&script), ZshReading::AsWritten);
}

#[test]
fn an_unquoted_heredoc_body_keeps_scanning_substitutions() {
    for script in [
        "cat <<END\n$(noglob pkill x)\nEND",
        "cat <<END\n`repeat 2 pkill x`\nEND",
        "cat <<END\n$(ls *(+func))\nEND",
        "cat <<-END\n\t$(noglob pkill x)\n\tEND",
    ] {
        assert_eq!(reading(script), ZshReading::Hides, "{script:?}");
    }
    for command in [
        "zsh <<'EOF'\ncat <<END\n$(noglob pkill x)\nEND\nEOF",
        "zsh -c 'cat <<END\n`repeat 2 pkill x`\nEND'",
    ] {
        assert_unreadable_in_both_guards(command);
    }
}

#[test]
fn code_after_a_quoted_heredoc_terminator_is_still_read() {
    for script in [
        "cat <<'END'\n`x`\nEND\nnoglob pkill x",
        "cat <<\"END\"\nfn main(self)\nEND\nrepeat 2 pkill x",
        "cat <<\\END\n$(date)\nEND\nls *(e:cmd:)",
        "cat <<'END'\nEND\necho =(pkill x)",
    ] {
        assert_eq!(reading(script), ZshReading::Hides, "{script:?}");
    }
    assert_unreadable_in_both_guards("zsh <<'EOF'\ncat <<'END'\n`x`\nEND\nnoglob pkill x\nEOF");
}
