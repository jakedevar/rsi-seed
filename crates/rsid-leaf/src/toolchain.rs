//! The Rust toolchain a project pins, and the program that resolves it.
//!
//! A distribution's `cargo` ignores `rust-toolchain.toml`; rustup's proxies
//! honor it. So a job and a session's shell of a project that pins a toolchain
//! run the `cargo` proxy beside the configured resolver.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use nix::fcntl::OFlag;

/// The resolver: a program name, searched like a provider CLI, or an absolute
/// path to it.
pub const RESOLVER_ENV: &str = "SEED_TOOLCHAIN_RESOLVER";
const DEFAULT_RESOLVER: &str = "rustup";
/// In rustup's order: the legacy name wins when both exist.
const PIN_FILES: [&str; 2] = ["rust-toolchain", "rust-toolchain.toml"];
const MAX_PIN_BYTES: u64 = 64 * 1024;
const MAX_CHANNEL_BYTES: usize = 128;
const MAX_ANSWER_CHARS: usize = 512;
const RESOLVER_TIMEOUT: Duration = Duration::from_secs(30);

static INSTALLED: OnceLock<ToolchainResolver> = OnceLock::new();

/// The program that resolves a pinned toolchain, with rustup's interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolchainResolver {
    /// Searched on `PATH`, then in the provider CLI install directories.
    Named(String),
    /// Configured by path and taken at its word.
    Program(PathBuf),
}

impl Default for ToolchainResolver {
    fn default() -> Self {
        Self::Named(DEFAULT_RESOLVER.to_owned())
    }
}

/// A found resolver and the directory its proxies are in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proxy {
    pub program: PathBuf,
    pub dir: PathBuf,
}

impl ToolchainResolver {
    /// # Errors
    /// The value is neither a bare program name nor an absolute path.
    pub fn parse(value: &str) -> Result<Self, String> {
        if Path::new(value).is_absolute() {
            Ok(Self::Program(PathBuf::from(value)))
        } else if value.is_empty() || value.contains('/') {
            Err(format!(
                "{RESOLVER_ENV}={value:?}: give a program name or an absolute path"
            ))
        } else {
            Ok(Self::Named(value.to_owned()))
        }
    }

    /// [`RESOLVER_ENV`], else rustup.
    ///
    /// # Errors
    /// As [`Self::parse`].
    pub fn from_env() -> Result<Self, String> {
        rsi_common::identity::env_nonempty(RESOLVER_ENV)
            .map_or_else(|_| Ok(Self::default()), |value| Self::parse(&value))
    }

    /// Find the resolver and the `cargo` proxy beside it. Nothing is run.
    ///
    /// # Errors
    /// What was looked for and why it cannot be used.
    pub fn locate(&self, path: Option<OsString>) -> Result<Proxy, String> {
        let program = match self {
            Self::Program(program) => program.clone(),
            Self::Named(name) => {
                let home = rsi_common::identity::env_var_os("HOME").map(PathBuf::from);
                crate::provider_cli::resolve_with(name, path, home.as_deref()).ok_or_else(|| {
                    format!("`{name}` on PATH and in the CLI install directories: not found")
                })?
            }
        };
        let executable = |file: &Path| {
            std::fs::metadata(file)
                .ok()
                .filter(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        };
        let shown = program.display();
        let resolver =
            executable(&program).ok_or_else(|| format!("`{shown}`: not an executable program"))?;
        let dir = program
            .parent()
            .filter(|dir| dir.is_absolute())
            .ok_or_else(|| format!("`{shown}`: not an absolute path"))?
            .to_path_buf();
        let cargo = executable(&dir.join("cargo"))
            .ok_or_else(|| format!("`{shown}`: no `cargo` proxy beside it"))?;
        // A resolver found by name must be the `cargo` beside it, as rustup
        // installs its proxies, or that `cargo` is some other compiler.
        if matches!(self, Self::Named(_))
            && (resolver.dev(), resolver.ino()) != (cargo.dev(), cargo.ino())
        {
            return Err(format!("`{shown}`: the `cargo` beside it is not its proxy"));
        }
        Ok(Proxy { program, dir })
    }
}

/// Set the daemon's resolver, once, at start.
pub fn install(resolver: ToolchainResolver) {
    let _ = INSTALLED.set(resolver);
}

#[must_use]
pub fn installed() -> ToolchainResolver {
    INSTALLED.get().cloned().unwrap_or_default()
}

/// What a toolchain file pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinnedToolchain {
    Channel(String),
    Path(PathBuf),
}

/// A project's toolchain file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectPin {
    pub file: PathBuf,
    /// An error: the file is there and what it pins cannot be read.
    pub toolchain: Result<PinnedToolchain, String>,
}

/// The pin of the project `cwd` is in: the nearest toolchain file up to the
/// repository root. `None` when the project pins no toolchain.
#[must_use]
pub fn project_pin(cwd: &Path) -> Option<ProjectPin> {
    for dir in cwd.ancestors() {
        for name in PIN_FILES {
            let file = dir.join(name);
            if file.symlink_metadata().is_ok() {
                let toolchain = read_pin(&file).transpose()?;
                return Some(ProjectPin { file, toolchain });
            }
        }
        if dir.join(".git").symlink_metadata().is_ok() {
            break;
        }
    }
    None
}

// The file is the agent's and the daemon reads it unfenced: follow no link,
// block on no pipe and quote nothing from a file that does not parse.
fn read_pin(file: &Path) -> Result<Option<PinnedToolchain>, String> {
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(file)
        .map_err(|error| format!("reading it (symbolic links are not followed): {error}"))?;
    if !handle.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err("reading it: not a regular file".to_owned());
    }
    let mut text = String::new();
    handle
        .take(MAX_PIN_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("reading it: {error}"))?;
    if text.len() as u64 > MAX_PIN_BYTES {
        return Err(format!("reading it: over {MAX_PIN_BYTES} bytes"));
    }
    // The legacy file may hold just a channel name.
    let line = text.trim();
    if file.extension().is_none() && line.lines().count() == 1 && !line.contains(['[', '=']) {
        return channel(line).map(Some);
    }
    let table: toml::Table =
        toml::from_str(&text).map_err(|_| "parsing it: not valid TOML".to_owned())?;
    let Some(toolchain) = table.get("toolchain") else {
        return Ok(None);
    };
    match (toolchain.get("channel"), toolchain.get("path")) {
        (None, None) => Ok(None),
        (Some(name), None) => channel(name.as_str().unwrap_or_default()).map(Some),
        (None, Some(path)) => {
            let path = path
                .as_str()
                .filter(|path| !path.is_empty())
                .ok_or("parsing it: `toolchain.path` is not a path")?;
            let base = file.parent().unwrap_or_else(|| Path::new("/"));
            Ok(Some(PinnedToolchain::Path(base.join(path))))
        }
        (Some(_), Some(_)) => Err("parsing it: both `channel` and `path`".to_owned()),
    }
}

// A toolchain name, which the resolver can read as neither an option nor a path.
fn channel(name: &str) -> Result<PinnedToolchain, String> {
    let named = !name.is_empty()
        && name.len() <= MAX_CHANNEL_BYTES
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte));
    if named {
        Ok(PinnedToolchain::Channel(name.to_owned()))
    } else {
        Err("parsing it: the channel is not a toolchain name".to_owned())
    }
}

impl ProjectPin {
    /// Why this project cannot be built: the pin and what was tried.
    #[must_use]
    pub fn unresolved(&self, tried: &str) -> String {
        let pins = match &self.toolchain {
            Ok(PinnedToolchain::Channel(name)) => format!("toolchain `{name}`"),
            Ok(PinnedToolchain::Path(path)) => format!("the toolchain at `{}`", path.display()),
            Err(_) => "a toolchain".to_owned(),
        };
        format!(
            "{} pins {pins}; tried {tried}. No other compiler is used: install the \
             toolchain, or set {RESOLVER_ENV} to the program that resolves it.",
            self.file.display()
        )
    }
}

/// Ask the resolver whether the pinned toolchain is installed. It is asked
/// about a name, with `/` as its directory and home, so it reads nothing the
/// project wrote and runs none of it outside a fence.
///
/// # Errors
/// What was tried and what it answered.
pub async fn check_installed(
    toolchain: &PinnedToolchain,
    proxy: &Proxy,
    env: Vec<(OsString, OsString)>,
) -> Result<(), String> {
    let name = match toolchain {
        PinnedToolchain::Channel(name) => name,
        PinnedToolchain::Path(path) => {
            let rustc = path.join("bin/rustc");
            return rustc
                .is_file()
                .then_some(())
                .ok_or_else(|| format!("`{}`: no such file", rustc.display()));
        }
    };
    let tried = format!(
        "`{} which --toolchain {name} rustc`",
        proxy.program.display()
    );
    let mut command = tokio::process::Command::new(&proxy.program);
    command
        .args(["which", "--toolchain", name.as_str(), "rustc"])
        .env_clear()
        .envs(env)
        .env("HOME", "/")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(RESOLVER_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(output)) => {
            let answer: String = String::from_utf8_lossy(&output.stderr)
                .trim()
                .chars()
                .take(MAX_ANSWER_CHARS)
                .collect();
            Err(format!("{tried}, which {}: {answer}", output.status))
        }
        Ok(Err(error)) => Err(format!("{tried}: {error}")),
        Err(_) => Err(format!(
            "{tried}: no answer in {}s",
            RESOLVER_TIMEOUT.as_secs()
        )),
    }
}

/// `PATH` for a session's command in `cwd`: the proxies first when its project
/// pins a toolchain. `None` leaves `PATH` as it is. The caller also drops an
/// inherited `RUSTUP_TOOLCHAIN`, which would beat the pin.
#[must_use]
pub fn session_path(cwd: &Path, base: Option<&OsStr>) -> Option<OsString> {
    let pin = project_pin(cwd)?;
    let proxy = match installed().locate(base.map(OsStr::to_os_string)) {
        Ok(proxy) => proxy,
        Err(tried) => {
            tracing::warn!("{}", pin.unresolved(&tried));
            return None;
        }
    };
    let base = base.unwrap_or_else(|| OsStr::new("/usr/bin:/bin"));
    let rest = std::env::split_paths(base).filter(|dir| *dir != proxy.dir);
    std::env::join_paths(std::iter::once(proxy.dir.clone()).chain(rest)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: &str = "nightly-2001-02-03";

    fn program(path: &Path, body: &str) {
        std::fs::write(path, body).expect("write program");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    // A stand-in rustup with its `cargo` proxy, a link to it.
    fn rustup(dir: &Path) -> PathBuf {
        let rustup = dir.join("rustup");
        program(
            &rustup,
            "#!/bin/sh\n[ \"$3\" = nightly-2001-02-03 ] && exit 0\necho \"no $3\" >&2\nexit 1\n",
        );
        std::os::unix::fs::symlink("rustup", dir.join("cargo")).expect("proxy");
        rustup
    }

    fn pinning(name: &str, text: &str) -> tempfile::TempDir {
        let project = tempfile::tempdir().expect("project");
        std::fs::create_dir(project.path().join(".git")).expect("repository");
        std::fs::write(project.path().join(name), text).expect("pin");
        project
    }

    fn pinned(dir: &Path) -> Option<Result<PinnedToolchain, String>> {
        project_pin(dir).map(|pin| pin.toolchain)
    }

    #[test]
    fn the_resolver_value_is_a_name_or_an_absolute_path() {
        assert_eq!(
            ToolchainResolver::parse("rustup"),
            Ok(ToolchainResolver::default())
        );
        assert_eq!(
            ToolchainResolver::parse("/opt/rustup"),
            Ok(ToolchainResolver::Program("/opt/rustup".into()))
        );
        assert!(ToolchainResolver::parse("bin/rustup").is_err());
        assert!(ToolchainResolver::parse("").is_err());
    }

    #[test]
    fn a_pin_is_read_from_either_file_up_to_the_repository_root() {
        let channel = Some(Ok(PinnedToolchain::Channel(CHANNEL.into())));
        let toml = format!("[toolchain]\nchannel = \"{CHANNEL}\"\n");
        let project = pinning("rust-toolchain.toml", &toml);
        let below = project.path().join("a/b");
        std::fs::create_dir_all(&below).expect("subdirectory");
        assert_eq!(pinned(&below), channel);
        let legacy = pinning("rust-toolchain", &format!("{CHANNEL}\n"));
        assert_eq!(pinned(legacy.path()), channel);
        let path = pinning("rust-toolchain.toml", "[toolchain]\npath = \"tools\"\n");
        assert_eq!(
            pinned(path.path()),
            Some(Ok(PinnedToolchain::Path(path.path().join("tools"))))
        );
    }

    #[test]
    fn a_project_without_a_toolchain_of_its_own_pins_nothing() {
        let plain = pinning("README.md", "");
        assert_eq!(pinned(plain.path()), None);
        let components = pinning(
            "rust-toolchain.toml",
            "[toolchain]\ncomponents = [\"clippy\"]\n",
        );
        assert_eq!(pinned(components.path()), None);
        // A file above the repository is not the project's.
        let outer = pinning("rust-toolchain", "stable\n");
        let inner = outer.path().join("inner");
        std::fs::create_dir_all(inner.join(".git")).expect("nested repository");
        assert_eq!(pinned(&inner), None);
    }

    #[test]
    fn an_unreadable_pin_is_an_error_that_quotes_nothing() {
        for (name, text) in [
            ("rust-toolchain", "--secret-option"),
            ("rust-toolchain.toml", "secret ="),
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = \"a/secret\"\n",
            ),
        ] {
            let project = pinning(name, text);
            let why = pinned(project.path())
                .expect("a pin")
                .expect_err("unreadable");
            assert!(!why.contains("secret"), "{why}");
        }
        let linked = pinning("target", "stable\n");
        std::os::unix::fs::symlink("target", linked.path().join("rust-toolchain")).expect("link");
        assert!(pinned(linked.path()).expect("a pin").is_err());
    }

    #[test]
    fn a_resolver_found_by_name_must_be_the_cargo_beside_it() {
        let tools = tempfile::tempdir().expect("tools");
        let program_path = rustup(tools.path());
        let path = Some(tools.path().as_os_str().to_owned());
        assert_eq!(
            ToolchainResolver::default().locate(path.clone()),
            Ok(Proxy {
                program: program_path.clone(),
                dir: tools.path().to_path_buf()
            })
        );
        std::fs::remove_file(tools.path().join("cargo")).expect("remove proxy");
        program(&tools.path().join("cargo"), "#!/bin/sh\n");
        let refused = ToolchainResolver::default()
            .locate(path)
            .expect_err("another compiler");
        assert!(refused.contains("not its proxy"), "{refused}");
        // A configured path is the operator's own statement.
        assert!(
            ToolchainResolver::Program(program_path)
                .locate(None)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn the_resolver_answers_whether_the_pinned_toolchain_is_installed() {
        let tools = tempfile::tempdir().expect("tools");
        let proxy = ToolchainResolver::Program(rustup(tools.path()))
            .locate(None)
            .expect("resolver");
        let ask = |name: &str| PinnedToolchain::Channel(name.to_owned());
        assert_eq!(
            check_installed(&ask(CHANNEL), &proxy, Vec::new()).await,
            Ok(())
        );
        let tried = check_installed(&ask("beta"), &proxy, Vec::new())
            .await
            .expect_err("not installed");
        assert!(
            tried.contains("which --toolchain beta rustc") && tried.contains("no beta"),
            "{tried}"
        );
    }

    #[test]
    fn a_session_in_a_pinned_project_gets_the_proxies_first() {
        let tools = tempfile::tempdir().expect("tools");
        rustup(tools.path());
        let base = OsString::from(format!("/usr/bin:{}", tools.path().display()));
        let project = pinning("rust-toolchain", "stable\n");
        assert_eq!(
            session_path(project.path(), Some(&base)),
            Some(OsString::from(format!(
                "{}:/usr/bin",
                tools.path().display()
            )))
        );
        let plain = pinning("README.md", "");
        assert_eq!(session_path(plain.path(), Some(&base)), None);
    }
}
