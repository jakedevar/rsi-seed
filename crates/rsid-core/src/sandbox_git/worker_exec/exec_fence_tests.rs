use super::*;

fn trusted(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[cfg(target_os = "linux")]
fn operation<'a>(args: &[&'a str], trusted: &'a [(String, String)]) -> Operation<'a> {
    Operation {
        program: OsStr::new("git"),
        args: args.iter().map(|arg| OsStr::new(*arg)).collect(),
        env: std::env::vars_os().collect(),
        trusted,
        system_config: None,
        deadline: Instant::now() + std::time::Duration::from_secs(10),
    }
}

#[test]
fn transport_protocols_are_the_defaults_with_the_trusted_policy_applied_8573() {
    let policy = trusted(&[
        ("protocol.codecommit.allow", "always"),
        ("protocol.ext.allow", "never"),
        ("protocol.git.allow", "never"),
    ]);
    assert_eq!(allowed_protocols(&policy), "codecommit:file:http:https:ssh");
}

#[test]
fn a_second_disarm_drops_only_the_first_passs_pin_descriptor_8573() {
    let mut command = Command::new("git");
    command.env("GIT_CONFIG_SYSTEM", "/proc/self/fd/9");
    drop_stale_pins(&mut command);
    assert_eq!(
        command.get_envs().collect::<Vec<_>>(),
        [(OsStr::new("GIT_CONFIG_SYSTEM"), None)]
    );
    command.env("GIT_CONFIG_SYSTEM", "/etc/gitconfig");
    drop_stale_pins(&mut command);
    assert_eq!(
        command.get_envs().collect::<Vec<_>>(),
        [(
            OsStr::new("GIT_CONFIG_SYSTEM"),
            Some(OsStr::new("/etc/gitconfig"))
        )]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_pins_name_every_argv_remote_before_the_system_include_8573() {
    let policy = trusted(&[("remote.up.uploadpack", "/opt/git-upload-pack")]);
    let mut fetch = operation(&["fetch", "-q", "up"], &policy);
    fetch.system_config = Some(Path::new("/etc/gitconfig"));
    assert_eq!(
        linux::remote_pins(&fetch),
        concat!(
            "[remote \"origin\"]\n",
            "\tuploadpack = \"git-upload-pack\"\n",
            "\treceivepack = \"git-receive-pack\"\n",
            "[remote \"up\"]\n",
            "\tuploadpack = \"/opt/git-upload-pack\"\n",
            "\treceivepack = \"git-receive-pack\"\n",
            "[include]\n",
            "\tpath = \"/etc/gitconfig\"\n",
        )
    );
}

#[cfg(target_os = "linux")]
#[test]
fn only_a_work_tree_operation_that_needs_no_shell_gets_an_allowlist_8573() {
    let allowlist = |entries: &[(&str, &str)]| {
        let policy = trusted(entries);
        linux::allowlist(&operation(&["status"], &policy)).unwrap()
    };
    let direct = std::fs::canonicalize("/usr/bin/env").unwrap();
    assert!(!allowlist(&[]).is_empty());
    assert!(allowlist(&[("diff.external", "/usr/bin/env")]).contains(&direct));
    for needs_shell in [
        [("core.hookspath", "/srv/hooks")],
        [("filter.lfs.process", "git-lfs filter-process")],
    ] {
        assert_eq!(
            allowlist(&needs_shell),
            Vec::<std::path::PathBuf>::new(),
            "{needs_shell:?}"
        );
    }
}
