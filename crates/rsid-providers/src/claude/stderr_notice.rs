//! Claude Code stderr lines that state an outcome RSI already chose, so they
//! are not reported as provider diagnostics (#7558).
//!
//! Every other stderr line keeps its path: a `WARN` per line, then one
//! `process_error` event that the session monitor logs at `ERROR` and shows in
//! the conversation as a provider diagnostic.

/// How Claude Code names the rules it dropped, between the count and the
/// settings files. `[observed]` claude 2.1.330.
const ALLOW_RULES: [&str; 2] = [
    " permissions.allow entry from ",
    " permissions.allow entries from ",
];

/// The reason that marks a working directory with no trust record of its own.
/// The other reasons the CLI gives for the same line (no working directory,
/// `--ignore-persisted-trust`, a session that moved folders) are not launches
/// RSI makes, so they stay reported.
const UNTRUSTED_WORKSPACE: &str = ": this workspace has not been trusted.";

/// Whether `line` is Claude Code's notice that it ignored the project-scoped
/// `permissions.allow` rules of an untrusted working directory:
///
/// `Ignoring 3 permissions.allow entries from .claude/settings.json: this
/// workspace has not been trusted. Run Claude Code interactively here once and
/// accept the trust dialog, or set projects[<dir>].hasTrustDialogAccepted:
/// true in <config>/.claude.json.`
///
/// A sandbox is a fresh directory, so it never has a trust record, and RSI
/// does not write one: `[observed]` 2.1.330 gates only project and local
/// `permissions.allow` and `permissions.additionalDirectories` on that record,
/// and a launch names its permissions itself. Under `bypassPermissions` an
/// allow rule approves nothing that is not approved already; under the
/// read-only `dontAsk` policy (#2758) the launch's own `--allowedTools` is
/// meant to be the whole allow list, so a rule from the checked-out project
/// must not add to it. The dropped rules are therefore the intended result on
/// every launch, and trusting the sandbox would only widen a read-only
/// session.
///
/// The `permissions.additionalDirectories` form of the line is still reported:
/// a dropped directory is not implied by the permission mode.
pub(crate) fn is_untrusted_workspace_allow_notice(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix("Ignoring ") else {
        return false;
    };
    let count = rest.bytes().take_while(u8::is_ascii_digit).count();
    if count == 0 {
        return false;
    }
    let rest = &rest[count..];
    ALLOW_RULES.iter().any(|rules| rest.starts_with(*rules)) && rest.contains(UNTRUSTED_WORKSPACE)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::is_untrusted_workspace_allow_notice as expected;

    /// The line as claude 2.1.330 prints it in a sandbox (hub journal, #7558).
    pub(crate) const OBSERVED: &str = "Ignoring 3 permissions.allow entries from .claude/settings.json: this workspace has not been trusted. Run Claude Code interactively here once and accept the trust dialog, or set projects[/home/op/.rsi/sandboxes/8ce45c67].hasTrustDialogAccepted: true in /home/op/.claude.json.";

    #[test]
    fn the_observed_sandbox_notice_is_expected() {
        assert!(expected(OBSERVED));
        assert!(expected(&format!("  {OBSERVED}\r")));
        assert!(expected(
            "Ignoring 1 permissions.allow entry from .claude/settings.local.json: this workspace has not been trusted. Run Claude Code interactively here once."
        ));
        assert!(expected(
            "Ignoring 12 permissions.allow entries from .claude/settings.json and .claude/settings.local.json: this workspace has not been trusted."
        ));
    }

    #[test]
    fn every_other_stderr_line_is_still_reported() {
        for line in [
            "",
            "Error: model not found",
            "this workspace has not been trusted.",
            // A dropped directory is not implied by the permission mode.
            "Ignoring 2 permissions.additionalDirectories entries from .claude/settings.json: this workspace has not been trusted.",
            // Reasons RSI's launches never produce.
            "Ignoring 3 permissions.allow entries from .claude/settings.json: a session with no working directory is never trusted.",
            "Ignoring 3 permissions.allow entries from .claude/settings.json: no workspace trust record counts in this process, because CLAUDE_CODE_IGNORE_PERSISTED_TRUST is set.",
            "Ignoring 3 permissions.allow entries from .claude/settings.json: this session has moved and still reads its project settings from the folder that it was launched in, so both folders must be trusted.",
            // Not the CLI's own line.
            "Ignoring permissions.allow entries from .claude/settings.json: this workspace has not been trusted.",
            "Ignoring 3 permissions.deny entries from .claude/settings.json: this workspace has not been trusted.",
            "warning: Ignoring 3 permissions.allow entries from .claude/settings.json: this workspace has not been trusted.",
        ] {
            assert!(!expected(line), "must stay reported: {line:?}");
        }
    }
}
