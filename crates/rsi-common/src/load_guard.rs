//! #7309: refuse agent shell commands that burn CPU for no purpose.
//!
//! To reproduce a test flake a worker ran
//! `for i in $(seq 60); do (while :; do :; done) & done` around a test run.
//! The spinners ran outside any job CPU quota, host load reached 140, and
//! worker launches in every project were held. The Claude `PreToolUse` hook
//! and the Harness shell tools call [`synthetic_load_refusal`] next to
//! [`crate::kill_guard::broad_kill_refusal`].
//!
//! Refused: a `while`/`until`/`for ((;;))` loop that never ends and whose body
//! only runs no-ops (`:`, `true`), `yes` sent to `/dev/null` or to `:`, and the
//! load generators `stress`, `stress-ng`, `cpuburn`, `lookbusy`, `burnP6` and
//! `openssl speed`. A loop whose body runs a real command (`sleep`, a test, a
//! `read` from a file) is allowed.
//!
//! It is a guard rail for cooperative agents, not a security boundary: it
//! reads the command text with the [`crate::kill_guard`] lexer and does not
//! follow scripts, aliases or variables.

use crate::kill_guard::{Scoped, command_word, scoped_commands};

/// What a refused command is told.
pub const SYNTHETIC_LOAD_REFUSAL: &str = "rsi refused this command (#7309): \
a busy loop (`while :; do :; done`, `while true; do :; done`, `for ((;;)); do :; done`), \
`yes >/dev/null`, `stress`, `stress-ng`, `cpuburn` and `openssl speed` burn CPU outside \
any job quota; sixty spinners once drove a host to load 140 and held every project's \
worker launches. To reproduce a race or a flake under load, run the test in an \
`AgentSubmitJob` test job: it runs under its own CPU quota and the daemon bounds it. \
A loop that waits on something (`while ! test -f x; do sleep 1; done`) is allowed.";

/// Programs that only generate load.
const LOAD_TOOLS: &[&str] = &[
    "stress",
    "stress-ng",
    "cpuburn",
    "lookbusy",
    "burnP6",
    "burnK6",
    "burnK7",
    "burnMMX",
    "burnBX",
];
/// Shell programs whose `-c` script is checked too.
const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh"];
/// Commands that do nothing.
const NO_OPS: &[&str] = &[":", "true", "false"];

/// `Some(reason)` when `command` starts a synthetic CPU load; `None` otherwise.
#[must_use]
pub fn synthetic_load_refusal(command: &str) -> Option<&'static str> {
    is_synthetic_load(command, 0).then_some(SYNTHETIC_LOAD_REFUSAL)
}

fn is_synthetic_load(script: &str, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let items = scoped_commands(script);
    for (index, item) in items.iter().enumerate() {
        let Scoped::Command(words) = item else {
            continue;
        };
        // `command_word` skips `while`/`until` (#7355), so the loop keyword
        // is read from the raw words before it.
        if let Some((keyword, condition)) = loop_keyword(words)
            && endless_condition(keyword, condition)
            && body_is_noop(&items, index + 1)
        {
            return true;
        }
        let Some((program, args)) = command_word(words) else {
            continue;
        };
        if LOAD_TOOLS.contains(&program) {
            return true;
        }
        match program {
            "openssl" if args.first().is_some_and(|arg| arg == "speed") => return true,
            "yes" if yes_is_discarded(args, items.get(index + 1)) => return true,
            "for" if args.is_empty() => {
                if let Some(after) = endless_arithmetic_for(&items, index + 1)
                    && body_is_noop(&items, after)
                {
                    return true;
                }
            }
            _ => {}
        }
        if SHELLS.contains(&program)
            && let Some(position) = args.iter().position(|arg| arg == "-c")
            && let Some(inner) = args.get(position + 1)
            && is_synthetic_load(inner, depth + 1)
        {
            return true;
        }
    }
    false
}

/// `yes >/dev/null`, or `yes | :` / `yes | cat >/dev/null`: its output goes
/// nowhere, so the only effect is the CPU it burns. `yes | head -5` is fine.
fn yes_is_discarded(args: &[String], next: Option<&Scoped>) -> bool {
    if args.iter().any(|arg| arg.contains("/dev/null")) {
        return true;
    }
    let Some(Scoped::Command(words)) = next else {
        return false;
    };
    let Some((program, next_args)) = command_word(words) else {
        return false;
    };
    NO_OPS.contains(&program)
        || (matches!(program, "cat" | "tee" | "pv" | "wc" | "cksum")
            && next_args.iter().any(|arg| arg.contains("/dev/null")))
}

/// The `while`/`until` keyword that opens a simple command and the condition
/// words after it, past leading `if`/`then`/`elif`/`else`/`do` (a loop nested
/// in another construct: `for i in 1 2; do while :; do :; done; done`).
fn loop_keyword(words: &[String]) -> Option<(&str, &[String])> {
    let start = words
        .iter()
        .position(|word| !matches!(word.as_str(), "if" | "then" | "elif" | "else" | "do"))?;
    let keyword = words[start].as_str();
    matches!(keyword, "while" | "until").then(|| (keyword, &words[start + 1..]))
}

/// `while :`, `while true`, `until false`: a condition that never changes.
fn endless_condition(program: &str, args: &[String]) -> bool {
    match (program, args) {
        ("while", [word]) => matches!(word.as_str(), ":" | "true"),
        ("until", [word]) => word == "false",
        _ => false,
    }
}

/// `for ((;;))` and `for (( ; ; ))`: the lexer reads the parentheses as two
/// nested scopes with no words in them. Returns the index just after them.
fn endless_arithmetic_for(items: &[Scoped], start: usize) -> Option<usize> {
    if !matches!(items.get(start), Some(Scoped::Enter)) {
        return None;
    }
    let mut depth = 0usize;
    for (offset, item) in items[start..].iter().enumerate() {
        match item {
            Scoped::Enter => depth += 1,
            Scoped::Exit => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(start + offset + 1);
                }
            }
            Scoped::Command(_) => return None,
        }
    }
    None
}

/// Whether the loop body that starts at `items[start]` (a `do` command) holds
/// only no-op commands up to its `done`. A subshell or substitution in the body
/// counts as real work, and so does an unterminated body.
fn body_is_noop(items: &[Scoped], start: usize) -> bool {
    let mut seen_do = false;
    for item in &items[start.min(items.len())..] {
        let Scoped::Command(words) = item else {
            return false;
        };
        let body: &[String] = if seen_do {
            words
        } else if words.first().is_some_and(|word| word == "do") {
            seen_do = true;
            &words[1..]
        } else {
            return false;
        };
        if body.first().is_some_and(|word| word == "done") {
            return true;
        }
        if let Some((program, _)) = command_word(body)
            && !NO_OPS.contains(&program)
        {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(command: &str) -> bool {
        synthetic_load_refusal(command).is_some()
    }

    #[test]
    fn the_7309_spinner_is_refused() {
        assert!(refused(
            "for i in $(seq 60); do (while :; do :; done) & done; cargo test"
        ));
    }

    #[test]
    fn busy_loops_are_refused() {
        for command in [
            "while :; do :; done",
            "while true; do :; done",
            "while true; do true; done",
            "until false; do :; done",
            "while :\ndo\n  :\ndone",
            "(while :; do :; done) &",
            "while :; do :; done &",
            "for ((;;)); do :; done",
            "for (( ; ; )); do :; done",
            "for ((;;)); do true; done &",
            "bash -c 'while :; do :; done'",
            "sh -c \"echo go; while true; do :; done\"",
            "timeout 60 bash -c 'while :; do :; done'",
            "true && while :; do :; done",
            "for i in 1 2; do while :; do :; done; done",
            "if true; then until false; do :; done; fi",
            "for i in 1 2; do for ((;;)); do :; done; done",
            "while :; do while :; do :; done; done",
        ] {
            assert!(refused(command), "{command}");
        }
    }

    #[test]
    fn discarded_yes_and_load_tools_are_refused() {
        for command in [
            "yes >/dev/null",
            "yes > /dev/null",
            "yes 'x' > /dev/null &",
            "timeout 30 yes >/dev/null",
            "yes | :",
            "yes | true",
            "yes | cat >/dev/null",
            "stress --cpu 8 --timeout 60",
            "stress-ng --cpu 0",
            "/usr/bin/stress-ng --cpu 4",
            "sudo cpuburn",
            "lookbusy -c 90",
            "burnP6 &",
            "openssl speed",
            "openssl speed -multi 8 rsa2048",
            "nice -n 5 stress -c 2",
            "echo $(stress-ng --cpu 1)",
        ] {
            assert!(refused(command), "{command}");
        }
    }

    #[test]
    fn the_refusal_names_the_sanctioned_alternative() {
        let reason = synthetic_load_refusal("stress-ng --cpu 0").unwrap();
        assert!(reason.contains("AgentSubmitJob"), "{reason}");
        assert!(reason.contains("CPU quota"), "{reason}");
    }

    #[test]
    fn loops_that_do_real_work_are_allowed() {
        for command in [
            "while ! test -f x; do sleep 1; done",
            "while [ ! -f x ]; do sleep 1; done",
            "while true; do sleep 1; done",
            "while :; do sleep 0.5; test -f x && break; done",
            "while :; do cargo test -p rsi-common; done",
            "while read line; do echo \"$line\"; done < file",
            "while IFS= read -r line; do :; done < file",
            "while :; do (sleep 1); done",
            "until test -f x; do sleep 1; done",
            "for i in 1 2 3; do :; done",
            "for ((i = 0; i < 3; i++)); do :; done",
            "for f in *.log; do wc -l \"$f\"; done",
            "while :; do read -r line || break; done < file",
            "for i in 1 2; do while :; do sleep 1; done; done",
            "while :; do if test -f x; then break; fi; done",
            "while :; do while :; do sleep 1; done; done",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    #[test]
    fn yes_with_a_real_consumer_and_look_alike_text_are_allowed() {
        for command in [
            "yes | head -5",
            "yes | rm -ri tmp",
            "yes n | cp -i a b",
            "grep -rn stress crates/",
            "cargo test stress_test",
            "git log --grep='stress-ng'",
            "echo 'while :; do :; done'",
            "echo \"yes > /dev/null\"",
            "openssl x509 -in cert.pem -noout",
            "rg 'cpuburn' docs/",
            "cat <<'EOF'\nwhile :; do :; done\nstress --cpu 8\nEOF",
            "# stress-ng is refused\necho ok",
            "git commit -m \"refuse while :; do :; done\"",
        ] {
            assert!(!refused(command), "{command}");
        }
    }
}
