use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const EXPAND_ENVIRONMENT_OFF: &str = "--expand-environment=no";
pub const EXPAND_ENVIRONMENT_MIN_VERSION: u32 = 254;
pub const SERVICE_EXEC_SHELL: &str = "/bin/sh";
pub const SERVICE_EXEC_SCRIPT: &str = "exec \"$@\"";
pub const SERVICE_EXEC_NAME: &str = "rsi-exec";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const FAILED_PROBE_RETRY: Duration = Duration::from_secs(30);

pub fn parse_systemd_version(output: &str) -> Option<u32> {
    let mut words = output.split_whitespace();
    if words.next()? != "systemd" {
        return None;
    }
    let digits: String = words
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

type ProbeCache = HashMap<OsString, (Option<u32>, Instant)>;

fn probe_cache() -> &'static Mutex<ProbeCache> {
    static CACHE: OnceLock<Mutex<ProbeCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn run_version_probe(runner: &OsStr) -> Option<u32> {
    let mut child = Command::new(runner)
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut text);
        text
    });
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let text = reader.join().ok()?;
    if !status?.success() {
        return None;
    }
    parse_systemd_version(&text)
}

pub fn probe_version(runner: &OsStr) -> Option<u32> {
    if let Some((version, probed_at)) = probe_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(runner).copied())
        && (version.is_some() || probed_at.elapsed() < FAILED_PROBE_RETRY)
    {
        return version;
    }
    let version = run_version_probe(runner);
    if let Ok(mut cache) = probe_cache().lock() {
        cache.insert(runner.to_os_string(), (version, Instant::now()));
    }
    version
}

pub fn resolve_on_path(program: impl AsRef<OsStr>, path: Option<&OsStr>) -> Option<PathBuf> {
    let ambient = crate::identity::env_var_os("PATH");
    let search = path.or(ambient.as_deref())?;
    std::env::split_paths(search)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(program.as_ref()))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn escape_os_word(word: &OsStr) -> Cow<'_, OsStr> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = word.as_bytes();
        if !bytes.contains(&b'$') {
            return Cow::Borrowed(word);
        }
        let mut escaped = Vec::with_capacity(bytes.len() + 4);
        for &byte in bytes {
            escaped.push(byte);
            if byte == b'$' {
                escaped.push(b'$');
            }
        }
        Cow::Owned(OsString::from_vec(escaped))
    }
    #[cfg(not(unix))]
    {
        match word.to_str() {
            Some(text) if text.contains('$') => Cow::Owned(OsString::from(text.replace('$', "$$"))),
            _ => Cow::Borrowed(word),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemdRunCompat {
    expand_environment_flag: bool,
}

impl SystemdRunCompat {
    pub const CURRENT: Self = Self {
        expand_environment_flag: true,
    };
    pub const LEGACY: Self = Self {
        expand_environment_flag: false,
    };

    pub fn from_version(version: Option<u32>) -> Self {
        Self {
            expand_environment_flag: version.is_some_and(|v| v >= EXPAND_ENVIRONMENT_MIN_VERSION),
        }
    }

    pub fn detect(runner: impl AsRef<OsStr>) -> Self {
        if cfg!(not(target_os = "linux")) {
            return Self::CURRENT;
        }
        let runner = runner.as_ref();
        let resolved = if Path::new(runner).components().count() > 1 {
            Some(PathBuf::from(runner))
        } else {
            resolve_on_path(runner, None)
        };
        match resolved {
            Some(runner) => Self::from_version(probe_version(runner.as_os_str())),
            None => Self::LEGACY,
        }
    }

    pub fn detect_in_path(path: Option<&OsStr>) -> Self {
        if cfg!(not(target_os = "linux")) {
            return Self::CURRENT;
        }
        match resolve_on_path("systemd-run", path) {
            Some(runner) => Self::detect(runner),
            None => Self::LEGACY,
        }
    }

    pub fn expand_environment_arg(self) -> Option<&'static str> {
        self.expand_environment_flag
            .then_some(EXPAND_ENVIRONMENT_OFF)
    }

    pub fn service_word(self, word: &str) -> Cow<'_, str> {
        if self.expand_environment_flag || !word.contains('$') {
            Cow::Borrowed(word)
        } else {
            Cow::Owned(word.replace('$', "$$"))
        }
    }

    pub fn escape_service_words(self, words: &mut [String]) {
        for word in words {
            if let Cow::Owned(escaped) = self.service_word(word) {
                *word = escaped;
            }
        }
    }

    pub fn service_command<I, S>(self, words: I) -> Vec<OsString>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        if self.expand_environment_flag {
            return words
                .into_iter()
                .map(|word| word.as_ref().to_os_string())
                .collect();
        }
        let mut command = vec![
            OsString::from(SERVICE_EXEC_SHELL),
            OsString::from("-c"),
            OsString::from(self.service_word(SERVICE_EXEC_SCRIPT).into_owned()),
            OsString::from(SERVICE_EXEC_NAME),
        ];
        command.extend(
            words
                .into_iter()
                .map(|word| escape_os_word(word.as_ref()).into_owned()),
        );
        command
    }

    pub fn service_string_command(self, words: &[String]) -> Vec<String> {
        self.service_command(words)
            .into_iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_first_line_of_systemd_version_output() {
        assert_eq!(
            parse_systemd_version("systemd 252 (252.23-1.amzn2023.0.1)\n+PAM +AUDIT"),
            Some(252)
        );
        assert_eq!(
            parse_systemd_version("systemd 262 (262.2-1-arch)"),
            Some(262)
        );
        assert_eq!(parse_systemd_version("systemd 255~rc1"), Some(255));
        assert_eq!(parse_systemd_version("not systemd"), None);
        assert_eq!(parse_systemd_version(""), None);
    }

    #[test]
    fn the_flag_needs_v254_and_an_unknown_version_is_treated_as_older() {
        for version in [Some(252), None] {
            assert_eq!(
                SystemdRunCompat::from_version(version),
                SystemdRunCompat::LEGACY
            );
            assert_eq!(
                SystemdRunCompat::from_version(version).expand_environment_arg(),
                None
            );
        }
        for version in [Some(254), Some(260)] {
            assert_eq!(
                SystemdRunCompat::from_version(version).expand_environment_arg(),
                Some("--expand-environment=no")
            );
        }
    }

    #[test]
    fn legacy_service_words_double_the_dollar_and_current_words_pass_through() {
        let word = "echo ${rsi_line%% *} $HOME $$";
        assert_eq!(
            SystemdRunCompat::LEGACY.service_word(word),
            "echo $${rsi_line%% *} $$HOME $$$$"
        );
        assert_eq!(SystemdRunCompat::CURRENT.service_word(word), word);
        assert!(matches!(
            SystemdRunCompat::LEGACY.service_word("plain"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn legacy_words_escape_in_place() {
        let mut words = vec!["a".to_string(), "${X}".to_string()];
        SystemdRunCompat::LEGACY.escape_service_words(&mut words);
        assert_eq!(words, ["a", "$${X}"]);
    }

    #[test]
    fn a_legacy_service_command_runs_behind_a_dollar_free_shell_word() {
        let words = ["/opt/${rsi}/tool", "${A} $$"].map(String::from);
        assert_eq!(
            SystemdRunCompat::LEGACY.service_string_command(&words),
            [
                "/bin/sh",
                "-c",
                "exec \"$$@\"",
                "rsi-exec",
                "/opt/$${rsi}/tool",
                "$${A} $$$$"
            ]
        );
        assert_eq!(
            SystemdRunCompat::CURRENT.service_string_command(&words),
            words
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_service_word_is_escaped_byte_for_byte() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let word = OsString::from_vec(b"\xff$x".to_vec());
        let command = SystemdRunCompat::LEGACY.service_command([word]);
        assert_eq!(command.last().unwrap().as_bytes(), b"\xff$$x");
    }

    #[cfg(target_os = "linux")]
    fn write_executable(path: &Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn fake_systemd_run(dir: &Path, version: u32) -> PathBuf {
        let body = dir.join("fake-systemd-run.sh");
        write_executable(
            &body,
            // #9627: load crate-local fake systemd-run fixture so exported workspaces compile cleanly.
            include_str!("../fixtures/fake-systemd-run.sh"),
        );
        let runner = dir.join(format!("systemd-run-{version}"));
        write_executable(
            &runner,
            &format!(
                "#!/bin/sh\nFAKE_SYSTEMD_VERSION={version} exec {} \"$@\"\n",
                body.display()
            ),
        );
        runner
    }

    #[cfg(target_os = "linux")]
    fn args_program(dir: &Path) -> PathBuf {
        let program_dir = dir.join("opt/${rsi}");
        std::fs::create_dir_all(&program_dir).unwrap();
        let program = program_dir.join("args");
        write_executable(&program, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
        program
    }

    #[cfg(target_os = "linux")]
    const AWKWARD_WORDS: [&str; 3] = ["${HOME} $$ ${NAME} $NAME", "plain", "$$${NAME}"];

    #[cfg(target_os = "linux")]
    fn awkward_launch_words(dir: &Path) -> Vec<OsString> {
        let mut words = vec![args_program(dir).into_os_string()];
        words.extend(AWKWARD_WORDS.map(OsString::from));
        words
    }

    #[cfg(target_os = "linux")]
    fn launch(runner: &Path, compat: SystemdRunCompat, mode: &str, words: &[OsString]) -> String {
        let mut command = Command::new(runner);
        command.args(["--user", "--collect", mode, "--setenv=NAME=from-the-unit"]);
        command.args(compat.expand_environment_arg());
        command.arg("--").args(words);
        let output = command.env_clear().output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detect_reads_the_version_from_the_runner_itself() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = fake_systemd_run(dir.path(), 252);
        let modern = fake_systemd_run(dir.path(), 257);
        assert_eq!(SystemdRunCompat::detect(&legacy), SystemdRunCompat::LEGACY);
        assert_eq!(SystemdRunCompat::detect(&modern), SystemdRunCompat::CURRENT);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unreadable_runner_is_treated_as_older_and_the_probe_sees_no_ambient_environment() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("systemd-run");
        write_executable(&broken, "#!/bin/sh\necho 'systemd 260'\nexit 1\n");
        assert_eq!(SystemdRunCompat::detect(&broken), SystemdRunCompat::LEGACY);
        let missing = dir.path().join("absent/systemd-run");
        assert_eq!(SystemdRunCompat::detect(&missing), SystemdRunCompat::LEGACY);
        let hermetic = dir.path().join("hermetic");
        std::fs::create_dir(&hermetic).unwrap();
        write_executable(
            &hermetic.join("systemd-run"),
            "#!/bin/sh\n[ -z \"${HOME+x}\" ] || exit 1\necho 'systemd 260'\n",
        );
        assert_eq!(
            SystemdRunCompat::detect_in_path(Some(hermetic.as_os_str())),
            SystemdRunCompat::CURRENT
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_transient_service_on_systemd_252_delivers_dollar_bytes_and_a_dollar_path_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let runner = fake_systemd_run(dir.path(), 252);
        let compat = SystemdRunCompat::detect(&runner);
        assert_eq!(compat, SystemdRunCompat::LEGACY);
        let words = awkward_launch_words(dir.path());
        let stdout = launch(
            &runner,
            compat,
            "--service-type=exec",
            &compat.service_command(&words),
        );
        assert_eq!(stdout.lines().collect::<Vec<_>>(), AWKWARD_WORDS);

        let naive: Vec<OsString> = words
            .iter()
            .map(|word| escape_os_word(word).into_owned())
            .collect();
        let refused = Command::new(&runner)
            .args(["--user", "--"])
            .args(&naive)
            .env_clear()
            .output()
            .unwrap();
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("Failed to find executable"),
            "{refused:?}"
        );

        let unescaped = Command::new(&runner)
            .args(["--user", "--setenv=NAME=from-the-unit", "--", "/bin/echo"])
            .args(["${NAME}", "$$"])
            .env_clear()
            .output()
            .unwrap();
        assert_eq!(unescaped.stdout, b"from-the-unit $\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_fake_rejects_the_flag_below_254_and_a_scope_never_expands() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = fake_systemd_run(dir.path(), 252);
        let rejected = Command::new(&legacy)
            .args(["--user", "--expand-environment=no", "--", "/bin/true"])
            .env_clear()
            .output()
            .unwrap();
        assert!(!rejected.status.success());

        let words = awkward_launch_words(dir.path());
        let scope = launch(&legacy, SystemdRunCompat::LEGACY, "--scope", &words);
        assert_eq!(scope.lines().collect::<Vec<_>>(), AWKWARD_WORDS);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_transient_service_on_a_current_systemd_passes_the_flag_and_the_bytes_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let runner = fake_systemd_run(dir.path(), 257);
        let compat = SystemdRunCompat::detect(&runner);
        assert_eq!(compat, SystemdRunCompat::CURRENT);
        let words = awkward_launch_words(dir.path());
        let stdout = launch(
            &runner,
            compat,
            "--service-type=exec",
            &compat.service_command(&words),
        );
        assert_eq!(stdout.lines().collect::<Vec<_>>(), AWKWARD_WORDS);
    }
}
