//! The Rust toolchain a project pins, and the program that resolves it.
//!
//! A distribution's `cargo` ignores `rust-toolchain.toml`; rustup's proxies
//! honor it. So a job and a session's shell of a project that pins a toolchain
//! run the `cargo` proxy beside the configured resolver.
//!
//! The daemon reads the toolchain file outside any fence, and an agent writes
//! it: of its text only a checked channel name is kept. A [`Proxy`] exists only
//! for a resolver that no session or job can have replaced ([`Reach`]).

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use nix::fcntl::OFlag;
use rsi_common::worker_fs_isolation::{
    ExtraPath, FsAccess, HostAnchors, SessionFsPolicy, never_grant, never_grant_conflict,
    old_harness_conflict,
};

/// The resolver: a program name, searched like a provider CLI, or an absolute
/// path to it.
pub const RESOLVER_ENV: &str = "SEED_TOOLCHAIN_RESOLVER";
const DEFAULT_RESOLVER: &str = "rustup";
/// In rustup's order: the legacy name wins when both exist.
const PIN_FILES: [&str; 2] = ["rust-toolchain", "rust-toolchain.toml"];
const MAX_PIN_BYTES: u64 = 64 * 1024;
const MAX_CHANNEL_BYTES: usize = 128;
const MAX_ANSWER_CHARS: usize = 512;
const MAX_LINKS: usize = 40;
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

/// A resolver this launch may use and the real directory its proxies are in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proxy {
    pub program: PathBuf,
    pub dir: PathBuf,
}

/// What one launch may read, and what sessions and jobs may write.
#[derive(Clone, Copy, Debug)]
pub struct Reach<'a> {
    pub anchors: &'a HostAnchors,
    pub extra: &'a [ExtraPath],
    pub working_dir: &'a Path,
    /// The launch's grants, made without regard to its pin. `None`: the launch
    /// is not fenced, and nothing here can hold it.
    pub policy: Option<&'a SessionFsPolicy>,
}

impl Reach<'_> {
    /// What this launch may write, and the roots that other launches get their
    /// sandboxes, targets and spools from.
    fn writable(&self) -> Vec<PathBuf> {
        let anchors = self.anchors;
        let roots = [
            Some(crate::worker_fs_isolation::host::canonical_or_same(
                self.working_dir,
            )),
            Some(anchors.sandbox_base.clone()),
            Some(anchors.data_dir.clone()),
            anchors
                .daemon_state_dir
                .as_ref()
                .map(|dir| dir.join("turns")),
            anchors.xdg_runtime_dir.clone(),
            anchors.build_volume.clone(),
            anchors.target_pool_root.clone(),
        ];
        let extra = self
            .extra
            .iter()
            .filter(|extra| extra.access == FsAccess::Rw)
            .map(|extra| PathBuf::from(&extra.path));
        let granted = self
            .policy
            .iter()
            .flat_map(|policy| &policy.grants)
            .filter(|grant| grant.access == FsAccess::Rw)
            .map(|grant| grant.path.clone());
        roots
            .into_iter()
            .flatten()
            .chain(extra)
            .chain(granted)
            .collect()
    }

    /// Why the launch may not use `files`, programs in the real directory
    /// `dir`: something can replace one, or its fence does not show it one.
    fn admit(&self, dir: &Path, files: [&Path; 2]) -> Result<(), String> {
        let mut read = vec![dir.to_path_buf()];
        let mut trusted = read.clone();
        for file in files {
            let places = places(file).map_err(|error| format!("`{}`: {error}", file.display()))?;
            read.extend(places.last().cloned());
            trusted.extend(places);
        }
        let writable = self.writable();
        let rules = never_grant(self.anchors);
        for place in &trusted {
            let shown = place.display();
            if let Some(root) = writable
                .iter()
                .find(|root| place.starts_with(root) || root.starts_with(place))
            {
                return Err(format!(
                    "`{shown}`: a session or a job can write `{}`",
                    root.display()
                ));
            }
            if never_grant_conflict(place, &rules).is_some()
                || old_harness_conflict(place, self.anchors).is_some()
            {
                return Err(format!("`{shown}`: no session or job may read it"));
            }
        }
        let hidden = self.policy.and_then(|policy| {
            read.iter()
                .find(|place| !policy.allows(place, FsAccess::Ro))
        });
        hidden.map_or(Ok(()), |place| {
            Err(format!(
                "`{}`: the fence of this launch does not let it read that",
                place.display()
            ))
        })
    }
}

/// Every link on the way to the file `path` names, then that file: whoever can
/// write one of them chooses the program.
fn places(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let names = |path: &Path| -> Vec<OsString> {
        let names = path.components().rev().filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        });
        names.collect()
    };
    let mut places = Vec::new();
    let mut at = PathBuf::from("/");
    let mut rest = names(path);
    while let Some(name) = rest.pop() {
        if name == ".." {
            at.pop();
            continue;
        }
        at.push(name);
        match std::fs::read_link(&at) {
            Ok(_) if places.len() == MAX_LINKS => {
                return Err(std::io::Error::other("too many symbolic links"));
            }
            Ok(target) => {
                places.push(at.clone());
                at.pop();
                if target.is_absolute() {
                    at = PathBuf::from("/");
                }
                rest.extend(names(&target));
            }
            // Not a link.
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
            Err(error) => return Err(error),
        }
    }
    places.push(at);
    Ok(places)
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

    /// Find the resolver and the `cargo` proxy beside it, for a launch with
    /// this reach. Nothing is run.
    ///
    /// # Errors
    /// What was looked for and why it cannot be used.
    pub fn locate(&self, path: Option<OsString>, reach: &Reach) -> Result<Proxy, String> {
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
        // Used by its real directory, so that a link to that decides nothing later.
        let (dir, name) = program
            .parent()
            .filter(|dir| dir.is_absolute())
            .and_then(|dir| std::fs::canonicalize(dir).ok())
            .zip(program.file_name())
            .ok_or_else(|| format!("`{shown}`: not an absolute path"))?;
        let proxy = dir.join("cargo");
        let cargo =
            executable(&proxy).ok_or_else(|| format!("`{shown}`: no `cargo` proxy beside it"))?;
        // A resolver found by name must be the `cargo` beside it, as rustup
        // installs its proxies, or that `cargo` is some other compiler.
        if matches!(self, Self::Named(_))
            && (resolver.dev(), resolver.ino()) != (cargo.dev(), cargo.ino())
        {
            return Err(format!("`{shown}`: the `cargo` beside it is not its proxy"));
        }
        let program = dir.join(name);
        reach.admit(&dir, [&program, &proxy])?;
        Ok(Proxy { program, dir })
    }
}

impl Proxy {
    /// `base` as a `PATH` with the proxies first.
    ///
    /// # Errors
    /// The directory cannot be named in a `PATH`.
    pub fn first_on(&self, base: &OsStr) -> Result<OsString, std::env::JoinPathsError> {
        let rest = std::env::split_paths(base).filter(|dir| *dir != self.dir);
        std::env::join_paths(std::iter::once(self.dir.clone()).chain(rest))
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

/// A project's toolchain file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectPin {
    pub file: PathBuf,
    /// The channel it names. An error, which quotes nothing: it names none that
    /// can be used.
    pub channel: Result<String, String>,
}

/// The pin of the project `cwd` is in: the nearest toolchain file up to the
/// repository root. `None` when the project pins no toolchain.
#[must_use]
pub fn project_pin(cwd: &Path) -> Option<ProjectPin> {
    for dir in cwd.ancestors() {
        for name in PIN_FILES {
            let file = dir.join(name);
            if file.symlink_metadata().is_ok() {
                let channel = read_pin(&file).transpose()?;
                return Some(ProjectPin { file, channel });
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
fn read_pin(file: &Path) -> Result<Option<String>, String> {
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
    let toolchain = toolchain
        .as_table()
        .ok_or("parsing it: `toolchain` is not a table")?;
    // The path is the agent's word: it is neither looked at nor repeated.
    if toolchain.contains_key("path") {
        return Err("reading it: path pins are not supported in jobs".to_owned());
    }
    toolchain
        .get("channel")
        .map(|name| channel(name.as_str().unwrap_or_default()))
        .transpose()
}

// A toolchain name, which the resolver can read as neither an option nor a path.
fn channel(name: &str) -> Result<String, String> {
    let named = !name.is_empty()
        && name.len() <= MAX_CHANNEL_BYTES
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte));
    if named {
        Ok(name.to_owned())
    } else {
        Err("parsing it: the channel is not a toolchain name".to_owned())
    }
}

impl ProjectPin {
    /// Why this project cannot be built: the pin and what was tried.
    #[must_use]
    pub fn unresolved(&self, tried: &str) -> String {
        let pins = self.channel.as_ref().map_or_else(
            |_| "a toolchain".to_owned(),
            |name| format!("toolchain `{name}`"),
        );
        format!(
            "{:?} pins {pins}; tried {tried}. No other compiler is used: pin an installed \
             toolchain by name, or set {RESOLVER_ENV} to the program that resolves it.",
            self.file
        )
    }

    /// `PATH` for the commands of a session in this project: the proxies first.
    /// `None` leaves `PATH` as it is. The caller also drops an inherited
    /// `RUSTUP_TOOLCHAIN`, which would beat the pin.
    #[must_use]
    pub fn session_path(
        &self,
        resolver: &ToolchainResolver,
        base: Option<&OsStr>,
        reach: &Reach,
    ) -> Option<OsString> {
        let proxy = resolver
            .locate(base.map(OsStr::to_os_string), reach)
            .inspect_err(|tried| tracing::warn!("{}", self.unresolved(tried)))
            .ok()?;
        proxy
            .first_on(base.unwrap_or_else(|| OsStr::new("/usr/bin:/bin")))
            .ok()
    }
}

/// Ask the resolver whether the toolchain `channel` is installed.
///
/// `command` runs [`Proxy::program`] in the environment, and the fence, of the
/// build it is asked for. It is asked about a name, with `/` as its directory,
/// home and temporary directory: no session can write there, and it reads
/// nothing the project wrote.
///
/// # Errors
/// What was tried and what it answered.
pub async fn check_installed(
    channel: &str,
    proxy: &Proxy,
    mut command: tokio::process::Command,
) -> Result<(), String> {
    let tried = format!(
        "`{} which --toolchain {channel} rustc`",
        proxy.program.display()
    );
    command
        .args(["which", "--toolchain", channel, "rustc"])
        .env("HOME", "/")
        .env("TMPDIR", "/")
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

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::worker_fs_isolation::FsGrant;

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

    fn pinned(dir: &Path) -> Option<Result<String, String>> {
        project_pin(dir).map(|pin| pin.channel)
    }

    // A host whose sessions work in `sandbox`, with the resolver in `tools`.
    struct Host {
        root: tempfile::TempDir,
        anchors: HostAnchors,
        sandbox: PathBuf,
        tools: PathBuf,
    }

    fn host() -> Host {
        let root = tempfile::tempdir().expect("host");
        let base = root.path().canonicalize().expect("canonical root");
        let home = base.join("home");
        let sandbox = home.join(".rsi-seed/sandboxes/a");
        let tools = base.join("tools");
        for dir in [&sandbox, &tools] {
            std::fs::create_dir_all(dir).expect("directory");
        }
        rustup(&tools);
        let anchors = HostAnchors {
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            home,
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        Host {
            root,
            anchors,
            sandbox,
            tools,
        }
    }

    impl Host {
        fn reach<'a>(
            &'a self,
            extra: &'a [ExtraPath],
            policy: Option<&'a SessionFsPolicy>,
        ) -> Reach<'a> {
            Reach {
                anchors: &self.anchors,
                extra,
                working_dir: &self.sandbox,
                policy,
            }
        }

        fn resolver(&self) -> ToolchainResolver {
            ToolchainResolver::Program(self.tools.join("rustup"))
        }
    }

    fn policy(grants: &[(&Path, FsAccess)]) -> SessionFsPolicy {
        SessionFsPolicy {
            grants: grants
                .iter()
                .map(|(path, access)| FsGrant {
                    path: path.to_path_buf(),
                    access: *access,
                    source: "test".into(),
                })
                .collect(),
            ..SessionFsPolicy::default()
        }
    }

    fn rw(path: &Path) -> ExtraPath {
        ExtraPath {
            path: path.display().to_string(),
            access: FsAccess::Rw,
        }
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
        let channel = Some(Ok(CHANNEL.to_owned()));
        let toml = format!("[toolchain]\nchannel = \"{CHANNEL}\"\n");
        let project = pinning("rust-toolchain.toml", &toml);
        let below = project.path().join("a/b");
        std::fs::create_dir_all(&below).expect("subdirectory");
        assert_eq!(pinned(&below), channel);
        let legacy = pinning("rust-toolchain", &format!("{CHANNEL}\n"));
        assert_eq!(pinned(legacy.path()), channel);
    }

    #[test]
    fn nothing_of_a_path_pin_is_kept() {
        let outside = tempfile::tempdir().expect("outside");
        std::fs::create_dir(outside.path().join("bin")).expect("bin");
        program(&outside.path().join("bin/rustc"), "#!/bin/sh\n");
        for (path, beside) in [
            ("secret-link", ""),
            ("../../secret", ""),
            ("tools\\nsecret: line", ""),
            ("secret", "channel = \"stable\"\n"),
        ] {
            let text = format!("[toolchain]\n{beside}path = \"{path}\"\n");
            let project = pinning("rust-toolchain.toml", &text);
            std::os::unix::fs::symlink(outside.path(), project.path().join("secret-link"))
                .expect("link");
            let pin = project_pin(project.path()).expect("a pin");
            let why = pin.channel.clone().expect_err("no channel");
            let said = format!("{pin:?} {}", pin.unresolved(&why));
            assert!(
                said.contains("path pins are not supported in jobs")
                    && said.contains("rust-toolchain.toml"),
                "{said}"
            );
            assert!(!said.contains("secret") && !said.contains('\n'), "{said}");
        }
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
            ("rust-toolchain.toml", "toolchain = \"secret\""),
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = \"stable\\nsecret\"\n",
            ),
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
        let host = host();
        let reach = host.reach(&[], None);
        let path = Some(host.tools.as_os_str().to_owned());
        assert_eq!(
            ToolchainResolver::default().locate(path.clone(), &reach),
            Ok(Proxy {
                program: host.tools.join("rustup"),
                dir: host.tools.clone()
            })
        );
        std::fs::remove_file(host.tools.join("cargo")).expect("remove proxy");
        program(&host.tools.join("cargo"), "#!/bin/sh\n");
        let refused = ToolchainResolver::default()
            .locate(path, &reach)
            .expect_err("another compiler");
        assert!(refused.contains("not its proxy"), "{refused}");
        // A configured path is the operator's own statement.
        assert!(host.resolver().locate(None, &reach).is_ok());
    }

    #[test]
    fn a_resolver_a_session_can_write_is_refused() {
        let host = host();
        let refused = |host: &Host, extra: &[ExtraPath], policy: Option<&SessionFsPolicy>| {
            let refused = host.resolver().locate(None, &host.reach(extra, policy));
            let refused = refused.expect_err("a session can replace it");
            assert!(refused.contains("can write"), "{refused}");
        };
        // An extra path that is, holds or lies in its directory; fenced or not.
        for extra in [
            host.tools.clone(),
            host.root.path().canonicalize().expect("root"),
            host.tools.join("cargo-extra"),
        ] {
            refused(&host, &[rw(&extra)], None);
        }
        refused(&host, &[], Some(&policy(&[(&host.tools, FsAccess::Rw)])));
        let read_only = ExtraPath {
            access: FsAccess::Ro,
            ..rw(&host.tools)
        };
        assert!(
            host.resolver()
                .locate(None, &host.reach(&[read_only], None))
                .is_ok()
        );
        // Another session's sandbox, reached through a link that looks harmless.
        let other = host.anchors.sandbox_base.join("b");
        std::fs::rename(&host.tools, &other).expect("move into a sandbox");
        std::os::unix::fs::symlink(&other, &host.tools).expect("link");
        refused(&host, &[], None);
    }

    #[test]
    fn a_link_a_session_can_write_on_the_way_to_the_resolver_is_refused() {
        let host = host();
        let base = host.root.path().canonicalize().expect("root");
        let (open, real) = (base.join("open"), base.join("real"));
        std::fs::create_dir(&open).expect("open");
        std::fs::rename(&host.tools, &real).expect("move");
        std::fs::create_dir(&host.tools).expect("tools");
        // tools/rustup -> open/step/rustup, open/step -> real: each end is safe.
        std::os::unix::fs::symlink(&real, open.join("step")).expect("step");
        for name in ["rustup", "cargo"] {
            std::os::unix::fs::symlink(open.join("step").join(name), host.tools.join(name))
                .expect("link");
        }
        assert!(host.resolver().locate(None, &host.reach(&[], None)).is_ok());
        let extra = [rw(&open)];
        let refused = host
            .resolver()
            .locate(None, &host.reach(&extra, None))
            .expect_err("the step can be changed");
        assert!(refused.contains("open/step"), "{refused}");
    }

    #[test]
    fn a_resolver_the_fence_does_not_show_is_refused() {
        let host = host();
        let shown = policy(&[(&host.tools, FsAccess::Ro)]);
        let hidden = policy(&[(Path::new("/usr"), FsAccess::Ro)]);
        let locate = |policy| host.resolver().locate(None, &host.reach(&[], Some(policy)));
        assert!(locate(&shown).is_ok());
        let refused = locate(&hidden).expect_err("out of sight");
        assert!(refused.contains("does not let it read"), "{refused}");
    }

    #[tokio::test]
    async fn the_resolver_answers_whether_the_pinned_toolchain_is_installed() {
        let host = host();
        let proxy = host
            .resolver()
            .locate(None, &host.reach(&[], None))
            .expect("resolver");
        let command = || tokio::process::Command::new(&proxy.program);
        assert_eq!(check_installed(CHANNEL, &proxy, command()).await, Ok(()));
        let tried = check_installed("beta", &proxy, command())
            .await
            .expect_err("not installed");
        assert!(
            tried.contains("which --toolchain beta rustc") && tried.contains("no beta"),
            "{tried}"
        );
    }

    #[tokio::test]
    async fn the_resolver_gets_no_directory_a_session_can_write() {
        let host = host();
        program(
            &host.tools.join("rustup"),
            "#!/bin/sh\necho \"$PWD $HOME $TMPDIR\" >&2\nexit 1\n",
        );
        let proxy = host
            .resolver()
            .locate(None, &host.reach(&[], None))
            .expect("resolver");
        let mut command = tokio::process::Command::new(&proxy.program);
        for name in ["HOME", "TMPDIR"] {
            command.env(name, &host.sandbox);
        }
        command.current_dir(&host.sandbox);
        let answer = check_installed(CHANNEL, &proxy, command)
            .await
            .expect_err("it always fails");
        assert!(answer.ends_with(": / / /"), "{answer}");
    }

    #[test]
    fn a_session_in_a_pinned_project_gets_the_proxies_first() {
        let host = host();
        let base = OsString::from(format!("/usr/bin:{}", host.tools.display()));
        let project = pinning("rust-toolchain", "stable\n");
        let pin = project_pin(project.path()).expect("a pin");
        let path = |extra: &[ExtraPath]| {
            pin.session_path(
                &ToolchainResolver::default(),
                Some(&base),
                &host.reach(extra, None),
            )
        };
        assert_eq!(
            path(&[]),
            Some(OsString::from(format!("{}:/usr/bin", host.tools.display())))
        );
        assert_eq!(path(&[rw(&host.tools)]), None);
    }
}
