//! The Rust toolchain a checkout pins, used only as it is already installed:
//! no program is run to find it, and nothing is granted for it.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use rsi_common::worker_fs_isolation::{FsAccess, SessionFsPolicy};
use rsid_core::bounded_read::read_text_bounded_nofollow;
use rsid_leaf::worker_fs_isolation::host::SandboxFsFacts;
use tokio::process::Command;

use crate::claude::LaunchConfig;

/// The legacy name comes first: rustup lets it win when both files exist.
const PIN_FILES: [&str; 2] = ["rust-toolchain", "rust-toolchain.toml"];
const PIN_FILE_MAX_BYTES: u64 = 16 * 1024;
const PIN_MAX_CHARS: usize = 100;
const REASON_MAX_CHARS: usize = 500;

/// An installed toolchain the worker fence lets a session read and not write.
#[derive(Debug)]
pub struct PinnedToolchain {
    pin: String,
    dir: PathBuf,
}

impl PinnedToolchain {
    #[must_use]
    pub fn cargo(&self) -> PathBuf {
        self.dir.join("bin/cargo")
    }

    /// `base` with this toolchain's programs in front.
    #[must_use]
    pub fn path_before(&self, base: Option<&OsStr>) -> OsString {
        super::prepend_path_dir(base, &self.dir.join("bin"))
    }

    /// # Errors
    /// One line when `policy` does not grant the toolchain, or lets its tree
    /// write any part of it.
    pub fn check(&self, policy: &SessionFsPolicy) -> Result<(), String> {
        let dir = &self.dir;
        let written = policy.grants.iter().any(|grant| {
            grant.access == FsAccess::Rw
                && (grant.path.starts_with(dir) || dir.starts_with(&grant.path))
        });
        let reason = if written {
            "a session may write"
        } else if policy.allows(dir, FsAccess::Ro) {
            return Ok(());
        } else {
            "the worker fence does not let a session read"
        };
        Err(unusable(&self.pin, &format!("{reason} {}", dir.display())))
    }
}

/// The toolchain the checkout at `facts.working_dir` pins, judged by what the
/// fence grants a session there. The mode does not matter: under `off` nothing
/// is confined, and the same toolchain is used.
///
/// # Errors
/// One line naming the pin and why it cannot be met.
pub fn for_session(facts: &SandboxFsFacts) -> Result<Option<PinnedToolchain>, String> {
    let Some(pin) = read_pin(&facts.working_dir)? else {
        return Ok(None);
    };
    let root = super::runtime().map_or_else(crate::config::default_toolchain_root, |runtime| {
        runtime.toolchain_root()
    });
    let (Some(root), Some(anchors)) = (root, super::anchors()) else {
        return Err(unusable(&pin, "this user has no home directory"));
    };
    let toolchain = installed(pin, &root)?;
    let extra = super::extra_paths();
    toolchain.check(&super::host_tools::in_process_policy(
        None, &anchors, facts, &extra,
    ))?;
    Ok(Some(toolchain))
}

/// Put the toolchain this checkout pins in front of the PATH of `cmd`.
pub(crate) fn put_first(cmd: &mut Command, facts: &SandboxFsFacts) -> Result<(), String> {
    if let Some(toolchain) = for_session(facts)? {
        let base = super::lookup(&super::env_snapshot(cmd), "PATH");
        cmd.env("PATH", toolchain.path_before(base.as_deref()));
    }
    Ok(())
}

/// Why the pin of this launch's checkout cannot be met, if it cannot.
#[must_use]
pub fn unmet(config: &LaunchConfig) -> Option<String> {
    for_session(&super::sandbox_facts(config)?).err()
}

fn unusable(pin: &str, reason: &str) -> String {
    let line = |text: &str, max| -> String {
        text.chars()
            .take(max)
            .flat_map(char::escape_debug)
            .collect()
    };
    format!(
        "the pinned Rust toolchain `{}` cannot be used: {}",
        line(pin, PIN_MAX_CHARS),
        line(reason, REASON_MAX_CHARS)
    )
}

fn read_pin(checkout: &Path) -> Result<Option<String>, String> {
    for file in PIN_FILES {
        match read_text_bounded_nofollow(&checkout.join(file), PIN_FILE_MAX_BYTES) {
            Ok(text) => return channel(file, &text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(unusable(file, &error.to_string())),
        }
    }
    Ok(None)
}

/// The channel name `text` pins; `None` when its `[toolchain]` names none.
fn channel(file: &str, text: &str) -> Result<Option<String>, String> {
    let bare = file == PIN_FILES[0] && text.trim().lines().count() == 1;
    let channel = if bare {
        text.trim().to_string()
    } else {
        let table: toml::Table = text
            .parse()
            .map_err(|_| unusable(file, "the file is not valid TOML"))?;
        let Some(section) = table.get("toolchain").and_then(toml::Value::as_table) else {
            return Err(unusable(file, "the file has no [toolchain] table"));
        };
        match (section.get("path"), section.get("channel")) {
            (Some(path), _) => {
                let path = path.as_str().unwrap_or("path");
                return Err(unusable(path, "it is a path, not a channel name"));
            }
            (None, None) => return Ok(None),
            (None, Some(channel)) => match channel.as_str() {
                Some(channel) => channel.to_string(),
                None => return Err(unusable(file, "its channel is not a string")),
            },
        }
    };
    let plain = channel.starts_with(|first: char| first.is_ascii_alphanumeric())
        && channel.len() <= PIN_MAX_CHARS
        && channel
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
    if plain {
        Ok(Some(channel))
    } else if channel.contains('/') {
        Err(unusable(&channel, "it is a path, not a channel name"))
    } else {
        Err(unusable(&channel, "it is not a plain channel name"))
    }
}

fn host_triple() -> String {
    let system = if cfg!(target_os = "macos") {
        "apple-darwin"
    } else {
        "unknown-linux-gnu"
    };
    format!("{}-{system}", std::env::consts::ARCH)
}

fn installed(pin: String, root: &Path) -> Result<PinnedToolchain, String> {
    let absent = || {
        unusable(
            &pin,
            &format!("it is not installed under {}", root.display()),
        )
    };
    let real = std::fs::canonicalize(root).map_err(|_| absent())?;
    let dir = [pin.clone(), format!("{pin}-{}", host_triple())]
        .iter()
        .map(|name| real.join(name))
        .find(|dir| std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()))
        .ok_or_else(absent)?;
    // A link would lead out of the directory the fence is asked about.
    let runs = |program: &str| {
        let path = dir.join("bin").join(program);
        std::fs::canonicalize(&path).is_ok_and(|real| real == path)
            && path.is_file()
            && nix::unistd::access(&path, nix::unistd::AccessFlags::X_OK).is_ok()
    };
    if !(runs("cargo") && runs("rustc")) {
        let reason = format!(
            "bin/cargo and bin/rustc are not both executable files of {}",
            dir.display()
        );
        return Err(unusable(&pin, &reason));
    }
    Ok(PinnedToolchain { pin, dir })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;

    use super::super::{ExtraPath, FenceProvider, HostAnchors, env_snapshot, lookup, plan};
    use super::*;

    const CHILD: &str = "PINNED_TOOLCHAIN_TEST_CHECKOUT";
    const CHILD_BIN: &str = "PINNED_TOOLCHAIN_TEST_BIN";

    struct Fixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        checkout: PathBuf,
    }

    fn fixture(pin: Option<&str>) -> Fixture {
        let dir = rsid_store::test_support::disk_backed_tempdir("pinned-toolchain-");
        let (home, checkout) = (dir.path().join("home"), dir.path().join("checkout"));
        std::fs::create_dir_all(home.join(".rustup/toolchains")).unwrap();
        std::fs::create_dir_all(&checkout).unwrap();
        if let Some(pin) = pin {
            std::fs::write(checkout.join("rust-toolchain.toml"), pin).unwrap();
        }
        Fixture {
            _dir: dir,
            home,
            checkout,
        }
    }

    fn install(home: &Path, name: &str) -> PathBuf {
        let bin = home.join(".rustup/toolchains").join(name).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for program in ["cargo", "rustc"] {
            let path = bin.join(program);
            std::fs::write(&path, format!("#!/bin/sh\necho made-up-{program}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    fn found(fixture: &Fixture) -> Result<Option<PathBuf>, String> {
        let Some(pin) = read_pin(&fixture.checkout)? else {
            return Ok(None);
        };
        let toolchain = installed(pin, &fixture.home.join(".rustup/toolchains"))?;
        toolchain.check(&policy(fixture, &[]))?;
        Ok(Some(toolchain.cargo()))
    }

    fn policy(fixture: &Fixture, extra: &[(&Path, FsAccess)]) -> SessionFsPolicy {
        let anchors = HostAnchors {
            home: fixture.home.clone(),
            data_dir: fixture.home.join(".rsi-seed"),
            sandbox_base: fixture.home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let inputs = rsi_common::worker_fs_isolation::LaunchFsInputs {
            working_dir: fixture.checkout.clone(),
            rustup_home: Some(fixture.home.join(".rustup")),
            extra: extra
                .iter()
                .map(|(path, access)| ExtraPath {
                    path: path.to_string_lossy().into_owned(),
                    access: *access,
                })
                .collect(),
            ..Default::default()
        };
        SessionFsPolicy::for_launch(&inputs, &anchors)
    }

    /// A host triple has an underscore: `nightly-x86_64-unknown-linux-gnu`.
    #[test]
    fn a_pin_may_name_the_host_itself() {
        let name = format!("made-up-{}", host_triple());
        let fixture = fixture(Some(&format!("[toolchain]\nchannel = \"{name}\"\n")));
        let bin = install(&fixture.home, &name);
        assert_eq!(found(&fixture), Ok(Some(bin.join("cargo"))));
        assert!(channel(PIN_FILES[0], "x86_64").is_ok());
    }

    #[test]
    fn an_installed_pin_is_found_by_its_name_or_its_name_and_host() {
        for name in ["made-up".to_string(), format!("made-up-{}", host_triple())] {
            let fixture = fixture(Some("[toolchain]\nchannel = \"made-up\"\n"));
            let bin = install(&fixture.home, &name);
            assert_eq!(found(&fixture), Ok(Some(bin.join("cargo"))));
        }
    }

    #[test]
    fn the_legacy_file_wins_and_a_file_without_a_channel_pins_nothing() {
        let fixture = fixture(Some("[toolchain]\ncomponents = [\"clippy\"]\n"));
        assert_eq!(found(&fixture), Ok(None));
        let bin = install(&fixture.home, "made-up");
        std::fs::write(fixture.checkout.join("rust-toolchain"), "made-up\n").unwrap();
        assert_eq!(found(&fixture), Ok(Some(bin.join("cargo"))));
        std::fs::remove_file(fixture.checkout.join("rust-toolchain")).unwrap();
        std::fs::remove_file(fixture.checkout.join("rust-toolchain.toml")).unwrap();
        assert_eq!(found(&fixture), Ok(None));
    }

    #[test]
    fn a_pin_that_cannot_be_met_is_one_bounded_line_naming_it() {
        let long = format!("[toolchain]\nchannel = \"{}\"\n", "x".repeat(9000));
        let large = format!("#{}\n", "x".repeat(PIN_FILE_MAX_BYTES as usize));
        for (pin, named, reason) in [
            (
                "[toolchain]\nchannel = \"made-up\"",
                "`made-up`",
                "not installed",
            ),
            ("[toolchain]\nchannel = \"/opt/x\"", "`/opt/x`", "is a path"),
            (
                "[toolchain]\npath = \"/opt/a\\nb\"",
                "`/opt/a\\nb`",
                "is a path",
            ),
            ("[toolchain]\nchannel = \"..\"", "`..`", "not a plain"),
            (
                "[toolchain]\nchannel = \"a\\u001b[2Jb\"",
                "`a\\u{1b}[2Jb`",
                "not a plain",
            ),
            (
                "[toolchain]\nchannel = 5",
                "`rust-toolchain.toml`",
                "not a string",
            ),
            (
                "channel = \"made-up\"",
                "`rust-toolchain.toml`",
                "no [toolchain]",
            ),
            ("made-up", "`rust-toolchain.toml`", "not valid TOML"),
            (&long, "`xxx", "not a plain"),
            (&large, "`rust-toolchain.toml`", "cap"),
        ] {
            let line = found(&fixture(Some(pin))).unwrap_err();
            assert!(line.contains(named) && line.contains(reason), "{line}");
            assert!(line.lines().count() == 1 && line.len() < 700, "{line}");
        }
    }

    #[test]
    fn a_pin_file_that_is_a_link_or_a_pipe_is_refused_without_waiting() {
        let linked = fixture(None);
        install(&linked.home, "made-up");
        let target = linked.home.join("pin");
        std::fs::write(&target, "[toolchain]\nchannel = \"made-up\"\n").unwrap();
        let file = linked.checkout.join("rust-toolchain.toml");
        std::os::unix::fs::symlink(&target, &file).unwrap();
        assert!(found(&linked).unwrap_err().contains("is a symlink"));
        std::fs::remove_file(&file).unwrap();
        nix::unistd::mkfifo(&file, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(found(&linked).unwrap_err().contains("not a regular file"));
    }

    #[test]
    fn a_toolchain_needs_both_programs_and_no_link_out_of_it() {
        let fixture = fixture(Some("[toolchain]\nchannel = \"made-up\"\n"));
        let bin = install(&fixture.home, "made-up");
        let rustc = bin.join("rustc");
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(found(&fixture).unwrap_err().contains("not both executable"));
        std::fs::remove_file(&rustc).unwrap();
        std::os::unix::fs::symlink("/bin/true", &rustc).unwrap();
        assert!(found(&fixture).unwrap_err().contains("not both executable"));
        let toolchains = fixture.home.join(".rustup/toolchains");
        std::fs::rename(toolchains.join("made-up"), toolchains.join("other")).unwrap();
        std::os::unix::fs::symlink("other", toolchains.join("made-up")).unwrap();
        assert!(found(&fixture).unwrap_err().contains("not installed"));
    }

    #[test]
    fn a_toolchain_the_fence_does_not_grant_or_lets_a_session_write_is_not_used() {
        let fixture = fixture(None);
        let bin = install(&fixture.home, "made-up");
        let dir = bin.parent().unwrap();
        let toolchain = installed("made-up".into(), dir.parent().unwrap()).unwrap();
        for writable in [dir, &bin, dir.parent().unwrap()] {
            let line = toolchain.check(&policy(&fixture, &[(writable, FsAccess::Rw)]));
            assert!(line.unwrap_err().contains("a session may write"));
        }
        let mut ungranted = policy(&fixture, &[]);
        ungranted
            .grants
            .retain(|grant| grant.source != "rustup_home");
        let line = toolchain.check(&ungranted).unwrap_err();
        assert!(line.contains("does not let a session read"), "{line}");
    }

    /// The host's home and rustup directory are process-wide, so a session's
    /// shell and CLI environment are read in a child of this test.
    #[tokio::test]
    async fn a_session_finds_the_pinned_cargo_first_and_no_other_path_change() {
        if let Some(checkout) = std::env::var_os(CHILD).map(PathBuf::from) {
            return in_the_child(&checkout, std::env::var_os(CHILD_BIN)).await;
        }
        let pin = "[toolchain]\nchannel = \"made-up-2026-01-02\"\n";
        let triple = format!(
            "made-up-2026-01-02-{}-unknown-linux-gnu",
            std::env::consts::ARCH
        );
        let met = fixture(Some(pin));
        let bin = install(&met.home, &triple);
        for (fixture, bin) in [
            (met, Some(bin)),
            (fixture(Some(pin)), None),
            (fixture(None), None),
        ] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", "--nocapture"])
                .arg("worker_isolation::pinned_toolchain::tests::a_session_finds_the_pinned_cargo_first_and_no_other_path_change")
                .env("HOME", &fixture.home)
                .env("RUSTUP_HOME", fixture.home.join(".rustup"))
                .env("PATH", "/usr/bin:/bin")
                .env(CHILD, &fixture.checkout)
                .env_remove(CHILD_BIN);
            // The session that runs this test may have its own.
            for name in rsi_common::identity::env_names() {
                if name.to_string_lossy().starts_with("SEED_") {
                    child.env_remove(name);
                }
            }
            if let Some(bin) = &bin {
                child.env(CHILD_BIN, bin);
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{bin:?}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    async fn in_the_child(checkout: &Path, bin: Option<OsString>) {
        let expected = bin.map_or_else(
            || "/usr/bin:/bin".to_string(),
            |bin| format!("{}:/usr/bin:/bin", bin.to_string_lossy()),
        );
        let scratch = SandboxExecutionScratch::prepare_for_test(checkout).unwrap();
        let shell = crate::harness_tools::shell::ShellTool::new(None, None, Some(scratch.clone()));
        let args = serde_json::json!({ "command": "printf %s \"$PATH\"" });
        let result = rsid_harness::tools::HarnessTool::execute(&shell, args, checkout).await;
        assert_eq!(result.output, expected, "{:?}", result.error_msg);

        let mut config = crate::launch_config_fixture::launch_config_for_provider_test("q");
        config.working_dir = Some(checkout.to_path_buf());
        config.execution_scratch = Some(scratch);
        let mut cmd = Command::new("/bin/true");
        plan(
            FenceProvider::ClaudeCli,
            &config,
            Path::new("/bin/true"),
            &mut cmd,
        )
        .unwrap();
        let path = lookup(&env_snapshot(&cmd), "PATH").unwrap();
        assert_eq!(path.to_string_lossy(), expected);
    }
}
