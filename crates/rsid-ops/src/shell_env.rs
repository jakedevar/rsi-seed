//! Shared environment rules for provider, session shell and job commands.

/// The shell level a session or job carries under `worker_fs_isolation=enforce`.
///
/// bash reads `~/.bashrc` even for `bash -c` when standard input is a socket
/// and its shell level (the inherited `SHLVL` plus one) is below 2: it takes
/// itself to be started by a remote shell daemon. The fence keeps the user's
/// profile unreadable, so bash would report `Permission denied` on every call.
/// It holds whatever the user's own shell is: the providers run bash.
pub const FENCED_SHELL_LEVEL: (&str, &str) = ("SHLVL", "2");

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
