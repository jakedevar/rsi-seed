//! Registry credentials in every Harness tool result, and the #7300 named-file
//! refusal for the `git` tool (#7586).
//!
//! #7427 redacted npm and Yarn registry auth values in the `exec` and `shell`
//! output only. The `git` tool, MCP tools and any later tool returned theirs
//! as they were (`git show HEAD:.npmrc`, `git grep -n _authToken`, a `diff` or
//! `log -p` that touches a tracked `.npmrc`). The daemon's tool registry now
//! applies [`redact_registry_output`] once to every result
//! ([`ToolResult::redact_registry_credentials`]), beside the transport-bearer
//! pass. A value the `exec` stream redactor already replaced is the marker,
//! which the shared pass keeps, so it is never redacted twice; a result
//! without a value is returned unchanged.
//!
//! #7596, #7598: the shared patterns ([`redact_registry_credentials`]) read a
//! key behind the markers of a unified or combined diff (`+_authToken=...`,
//! ` -_password=...`), the columns of `git log --graph`, a `--line-prefix`, an
//! output indicator and the brackets of `--word-diff`, so this module needs
//! no diff pass of its own; the stream redactor, the Claude hook and the store
//! writer read the same lines the same way. A prefix that holds a word
//! character is refused before git runs ([`git_read_refusal`]).

use crate::types::ToolResult;
use rsi_common::credential_file_guard::redact_registry_credentials;
use std::borrow::Cow;
use std::path::Path;

/// `text` with every npm and Yarn registry auth value replaced by
/// [`rsi_common::credential_file_guard::REGISTRY_CREDENTIAL_MARKER`]: the
/// shared whole-text pass. Text that holds no value is returned borrowed.
#[must_use]
pub fn redact_registry_output(text: &str) -> Cow<'_, str> {
    redact_registry_credentials(text)
}

/// The #7300 refusal for the `git` tool's exact argv (`show HEAD:.npmrc`,
/// `cat-file -p HEAD:.npmrc`, `log -p -- .npmrc`, `grep x -- .npmrc`), checked
/// like the same command in the `shell` tool, or `None`. The same check
/// refuses a diff prefix the redaction cannot read past (`log -p
/// --line-prefix=x`, #7598). Each word is quoted,
/// since the tool runs no shell: a `;` or `$(` in an argument is text for git,
/// never a second command.
#[must_use]
pub fn git_read_refusal(args: &[&str], working_dir: Option<&Path>) -> Option<ToolResult> {
    let mut command = String::from("git");
    for arg in args {
        command.push_str(" '");
        command.push_str(&arg.replace('\'', r"'\''"));
        command.push('\'');
    }
    let reason = rsi_common::credential_guard::credential_print_refusal_in(&command, working_dir)?;
    Some(ToolResult {
        success: false,
        output: String::new(),
        error_msg: Some(reason.to_string()),
    })
}

#[cfg(test)]
#[path = "credential_output_tests.rs"]
mod tests;
