// #7810: a scope's program gets its environment through the launcher's private environ, never an argv, and starts with only those names.

use std::ffi::OsString;
use std::path::PathBuf;

// Usage: <helper> --scoped-env-exec -- <program> [args]
pub const FLAG: &str = "--scoped-env-exec";
pub const CARRIED_PREFIX: &str = "SEED_SCOPED_ENV_";

#[must_use]
pub fn helper() -> PathBuf {
    super::helper_program()
}

#[must_use]
pub fn carried_name(name: &str) -> String {
    format!("{CARRIED_PREFIX}{name}")
}

pub fn carried_env(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    (inherited.into_iter())
        .filter_map(|(key, value)| {
            let name = key.to_str()?.strip_prefix(CARRIED_PREFIX)?;
            (!name.is_empty()).then(|| (OsString::from(name), value))
        })
        .collect()
}

pub fn command(
    args: &[OsString],
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
) -> Option<std::process::Command> {
    let [dash, program, rest @ ..] = args else {
        return None;
    };
    if dash != "--" || program.is_empty() {
        return None;
    }
    let mut command = std::process::Command::new(program);
    command.args(rest).env_clear().envs(carried_env(inherited));
    Some(command)
}

#[must_use]
pub fn exec_main(args: &[OsString]) -> i32 {
    let Some(mut command) = command(args, rsi_common::identity::env_for_child()) else {
        eprintln!("rsid: usage: {FLAG} -- <program> [args]");
        return 2;
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        eprintln!(
            "rsid: scoped env exec of {} failed: {error}",
            command.get_program().to_string_lossy()
        );
    }
    #[cfg(not(unix))]
    {
        eprintln!(
            "rsid: scoped env exec of {} needs Unix exec",
            command.get_program().to_string_lossy()
        );
    }
    126
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    fn os(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_helper_runs_a_path_with_an_equals_sign_verbatim_with_only_the_carried_env() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("a=b");
        std::fs::create_dir_all(&bin).unwrap();
        let server = bin.join("server=1");
        std::fs::write(
            &server,
            "#!/bin/sh\nprintf '[%s]\\n' \"$0\" \"$@\"\nexec /usr/bin/env\n",
        )
        .unwrap();
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = server.to_string_lossy().into_owned();
        let args = os(&["--", &program, "a b", "${HOME}", "K=V"]);
        let inherited = [
            ("SEED_SCOPED_ENV_MCP_API_TOKEN", "synthetic-token-7810"),
            (
                "SEED_SCOPED_ENV_DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/server/own/bus",
            ),
            ("SEED_SCOPED_ENV_INVOCATION_ID", "server-own-invocation"),
            ("XDG_RUNTIME_DIR", "/run/user/7810"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/7810/bus"),
            ("INVOCATION_ID", "systemd-stamp"),
            ("PATH", "/usr/bin:/bin"),
            ("SEED_SCOPED_ENV_", "empty-name"),
        ]
        .map(|(key, value)| (OsString::from(key), OsString::from(value)));

        let mut command = command(&args, inherited).expect("a well-formed helper line");
        assert_eq!(command.get_program(), server.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["a b", "${HOME}", "K=V"]
        );
        let output = command.current_dir(dir.path()).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            lines[..4],
            [
                format!("[{program}]").as_str(),
                "[a b]",
                "[${HOME}]",
                "[K=V]"
            ]
        );
        let env: BTreeMap<&str, &str> = (lines[4..].iter())
            .filter_map(|line| line.split_once('='))
            .filter(|(key, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(key))
            .collect();
        assert_eq!(
            env,
            BTreeMap::from([
                ("MCP_API_TOKEN", "synthetic-token-7810"),
                ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/server/own/bus"),
                ("INVOCATION_ID", "server-own-invocation"),
            ])
        );
    }

    #[test]
    fn a_malformed_helper_line_runs_nothing() {
        for bad in [
            &["/bin/true"][..],
            &["--"],
            &[],
            &["--", ""],
            &["-x", "/bin/true"],
        ] {
            assert!(command(&os(bad), std::iter::empty()).is_none(), "{bad:?}");
            assert_eq!(exec_main(&os(bad)), 2, "{bad:?}");
        }
    }
}
