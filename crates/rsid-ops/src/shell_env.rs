//! Shared environment rules for provider, session shell and job commands.

use std::ffi::OsStr;
use std::path::Path;

/// The `SHLVL` a session or job carries under `worker_fs_isolation=enforce`,
/// given the user's `SHELL`; `None` when that names a shell other than bash.
///
/// bash reads `~/.bashrc` even for `bash -c` when standard input is a socket
/// and its shell level (the inherited `SHLVL` plus one) is below 2: it takes
/// itself to be started by a remote shell daemon. The fence keeps the user's
/// profile unreadable, so bash would report `Permission denied` on every call.
#[must_use]
pub fn fenced_shell_level(user_shell: Option<&OsStr>) -> Option<(&'static str, &'static str)> {
    let other_shell =
        user_shell.is_some_and(|shell| Path::new(shell).file_name() != Some(OsStr::new("bash")));
    (!other_shell).then_some(("SHLVL", "2"))
}

/// Environment variables safe to pass to shell commands. Shared with the
/// Local provider's bash tool (`openai.rs`).
pub const SAFE_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "EDITOR",
    "VISUAL",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "SSH_AUTH_SOCK",
    // Development tools
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOPATH",
    "GOROOT",
    "NVM_DIR",
    "NODE_PATH",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_user_of_another_shell_keeps_their_shell_level() {
        for shell in [None, Some("/bin/bash"), Some("/usr/local/bin/bash")] {
            assert_eq!(
                fenced_shell_level(shell.map(OsStr::new)),
                Some(("SHLVL", "2")),
                "{shell:?}"
            );
        }
        for shell in ["/bin/zsh", "/usr/bin/fish", "/bin/sh"] {
            assert_eq!(fenced_shell_level(Some(OsStr::new(shell))), None, "{shell}");
        }
    }
}
