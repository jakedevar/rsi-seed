// #1272: an unquoted fish `(cmd)` is a command substitution, so both guards judge its inner command.

use crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL;
use crate::credential_guard::credential_print_refusal;
use crate::kill_guard::{
    BROAD_KILL_REFUSAL, UNREADABLE_REFUSAL, broad_kill_refusal, unreadable_refusal,
};

#[test]
fn a_fish_substitution_argument_that_names_a_credential_is_refused() {
    for command in [
        "fish -c 'cat (echo ~/.npmrc)'",
        "fish <<'EOF'\ncat (echo ~/.npmrc)\nEOF",
        "fish -s <<'EOF'\ncat (echo ~/.npmrc)\nEOF",
        "fish <<< 'cat (echo ~/.npmrc)'",
        "cat <<'EOF' | fish\ncat (echo ~/.npmrc)\nEOF",
        "fish -c 'cat (echo (echo ~/.npmrc))'",
        "fish -c 'cat $(echo ~/.npmrc)'",
        "fish -c 'echo hi; cat (echo ~/.npmrc)'",
        "fish -c 'echo \"(x)\"; cat (echo ~/.npmrc)'",
        "fish -c 'echo \"$(echo (echo ~/.npmrc))\"; cat (echo ~/.npmrc)'",
        "fish -c 'echo \"x\" | cat (echo ~/.npmrc)'",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(CREDENTIAL_FILE_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn a_fish_substitution_argument_that_kills_broadly_is_refused() {
    for command in [
        "fish -c 'kill (pgrep -f x)'",
        "fish <<'EOF'\nkill (pgrep -f x)\nEOF",
        "fish <<< 'kill (pgrep -f x)'",
        "cat <<'EOF' | fish\nkill (pgrep -f x)\nEOF",
        "fish -c 'kill (echo (pgrep -f x))'",
        "fish -c 'echo (pkill x)'",
    ] {
        assert_eq!(
            broad_kill_refusal(command),
            Some(BROAD_KILL_REFUSAL),
            "{command:?}"
        );
    }
}

#[test]
fn harmless_fish_substitutions_and_literal_parens_stay_allowed() {
    for command in [
        "fish -c 'echo (date)'",
        "fish -c 'set x (pwd)'",
        "fish -c \"echo '(not a sub)'\"",
        "fish -c 'echo \"(literal)\"'",
        "fish -c 'echo \\(literal\\)'",
        "fish -c 'echo (echo (date))'",
        "fish -c 'echo $(date)'",
        "fish -c 'echo hi # (comment'",
        "fish <<'EOF'\nset x (pwd)\nEOF",
        "echo 'echo (date)' | fish",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command:?}");
        assert_eq!(broad_kill_refusal(command), None, "{command:?}");
        assert_eq!(unreadable_refusal(command), None, "{command:?}");
    }
}

#[test]
fn an_unbalanced_fish_substitution_is_unreadable() {
    for command in [
        "fish -c 'echo (date'",
        "fish <<'EOF'\necho (date\nEOF",
        "fish -c 'echo (echo (date)'",
    ] {
        assert_eq!(
            unreadable_refusal(command),
            Some(UNREADABLE_REFUSAL),
            "{command:?}"
        );
    }
}
