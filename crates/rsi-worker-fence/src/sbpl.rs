// #1611: the pure Seatbelt (SBPL) renderer of a SessionFsPolicy, kept off the macOS cfg so every platform tests it.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use rsi_common::worker_fs_isolation::{
    FsAccess, FsGrant, HostAnchors, NeverGrantRule, SOURCE_DAEMON_SOCKET, SessionFsPolicy,
    SocketGrant, is_lexically_normal,
};

pub const RESIDUAL_LAUNCHD_REACHABLE: &str = "launchd_reachable";
// #1646: source tag of the daemon-bound repository object store grant.
pub const SOURCE_SEED_OBJECT_STORE: &str = "seed_object_store";

pub const SYSTEM_RO: &[&str] = &[
    "/System",
    "/usr",
    "/bin",
    "/sbin",
    "/Library/Frameworks",
    "/Library/Developer/CommandLineTools",
    "/Applications/Xcode.app",
    "/Library/Preferences/com.apple.dt.Xcode.plist",
    "/private/etc",
    "/private/var/db/timezone",
    "/private/var/db/dyld",
    "/private/var/select",
    "/private/var/run/resolv.conf",
];

pub const SYSTEM_RO_LITERALS: &[&str] = &["/"];

// #1611: named device files only; a /dev subtree would open every same-UID /dev/ttys* to a reader.
pub const SYSTEM_RW_FILES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
    "/dev/dtracehelper",
];

pub const SYSTEM_RW_TREES: &[&str] = &["/dev/fd"];

const PREFERENCES_SHM_PREFIX: &str = "apple.cfprefs.";
const MANAGED_PREFERENCES_DOMAIN: &str = "com.openai.codex";

pub const EXEC_DENIED: &[&str] = &[
    "/bin/launchctl",
    "/usr/bin/launchctl",
    "/usr/bin/open",
    "/usr/bin/osascript",
];

pub const MACH_DENIED: &[&str] = &[
    "com.apple.coreservices.launchservicesd",
    "com.apple.coreservices.appleevents",
];

// #1611: Seatbelt cannot tell who made a socket, so a tree reaches its own sockets through its launch-private trees only.
pub const OWN_SOCKET_SOURCES: &[&str] = &["sandbox", "tmpdir", "cargo_target"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRule {
    pub path: PathBuf,
    pub subtree: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Protected {
    pub deny: Vec<NeverGrantRule>,
    pub read_only: Vec<PathBuf>,
}

const MACOS_HOME_PROTECTED: &[&str] = &[
    rsi_common::identity::old_harness::HOME_DIR_NAME,
    "rsi",
    ".claude",
    ".claude.json",
    ".codex",
    ".gemini",
    "Library/Keychains",
];

#[must_use]
pub fn macos_protected(
    anchors: &HostAnchors,
    deny: &[PathBuf],
    read_only: &[PathBuf],
) -> Protected {
    let mut rules = rsi_common::worker_fs_isolation::never_grant(anchors);
    let extra = MACOS_HOME_PROTECTED
        .iter()
        .map(|name| anchors.home.join(name))
        .chain(std::iter::once(anchors.data_dir.join("memory")))
        .chain(deny.iter().cloned());
    for path in extra {
        let rule = NeverGrantRule::Subtree {
            path,
            except: Vec::new(),
        };
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    let mut read_only_paths = vec![
        anchors
            .data_dir
            .join(rsi_common::identity::INSTALL_DIR_NAME),
    ];
    for path in read_only {
        if !read_only_paths.contains(path) {
            read_only_paths.push(path.clone());
        }
    }
    Protected {
        deny: rules,
        read_only: read_only_paths,
    }
}

#[must_use]
pub fn residuals(policy: &SessionFsPolicy) -> Vec<String> {
    let mut out = policy.residuals.clone();
    if !out.iter().any(|name| name == RESIDUAL_LAUNCHD_REACHABLE) {
        out.push(RESIDUAL_LAUNCHD_REACHABLE.to_string());
    }
    out
}

fn text_of(path: &Path) -> Result<&str, String> {
    let text = path
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .ok_or_else(|| format!("a Seatbelt profile cannot name {}", path.display()))?;
    if !is_lexically_normal(text) {
        return Err(format!(
            "a Seatbelt profile needs an absolute, normalized path: {text}"
        ));
    }
    Ok(text)
}

fn quoted(path: &Path) -> Result<String, String> {
    let text = text_of(path)?;
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn regex_escaped(text: &str) -> Result<String, String> {
    if text.contains(['"', '\\']) || text.chars().any(char::is_control) {
        return Err(format!("a Seatbelt regex cannot name {text}"));
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ".^$|()[]{}*+?".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    Ok(out)
}

const READ: &str = "file-read* file-map-executable";
const WRITE: &str = "file-write* file-ioctl file-clone file-link";
const DATA: &str = "file-read-data file-read-xattr file-map-executable";

fn allow(out: &mut String, grant: &FsGrant) -> Result<(), String> {
    let path = quoted(&grant.path)?;
    let _infallible = match grant.access {
        FsAccess::Ro => writeln!(out, "(allow {READ} (subpath {path}))"),
        FsAccess::Rw => writeln!(out, "(allow {READ} {WRITE} (subpath {path}))"),
    };
    Ok(())
}

fn name_pattern(dir: &Path, middle: &str, name: &str) -> Result<String, String> {
    let parent = regex_escaped(text_of(dir)?.trim_end_matches('/'))?;
    let name = regex_escaped(name)?;
    Ok(format!("^{parent}/{middle}{name}"))
}

fn excluding(mut filter: String, exceptions: &[String]) -> String {
    if !exceptions.is_empty() {
        filter = format!("(require-all {filter}");
        for kept in exceptions {
            let _infallible = write!(filter, " (require-not {kept})");
        }
        filter.push(')');
    }
    filter
}

fn turn_grant(grant: &FsGrant, path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "turns")
        && grant.source == "daemon_owned"
        && grant.access == FsAccess::Rw
        && grant.path.parent() == Some(path)
}

// #1646: match only read-only daemon-bound object store grants beneath a Subtree deny.
fn object_store_grant(grant: &FsGrant, path: &Path) -> bool {
    grant.source == SOURCE_SEED_OBJECT_STORE
        && grant.access == FsAccess::Ro
        && grant.path.starts_with(path)
}

fn deny_rule(
    out: &mut String,
    rule: &NeverGrantRule,
    policy: &SessionFsPolicy,
) -> Result<(), String> {
    // #1614: an explicit allow outranks a broader file* deny even when the deny comes last.
    let mut rights = format!("{READ} file-read-metadata {WRITE}");
    let (file, socket) = match rule {
        NeverGrantRule::Subtree { path, except } => {
            // #1614: subtract exceptions from this deny only, so they cannot override another protection.
            let mut kept = Vec::new();
            for item in except {
                let filter = format!("(subpath {})", quoted(item)?);
                if !kept.contains(&filter) {
                    kept.push(filter.clone());
                    if !policy.grants.iter().any(|g| {
                        g.path == *item
                            && g.access == FsAccess::Rw
                            && g.source == "messaging_socket_dir"
                            && item == &path.join("cc-socks")
                    }) {
                        let _infallible = writeln!(out, "(deny {WRITE} {filter})");
                    }
                }
            }
            for grant in policy.grants.iter().filter(|g| turn_grant(g, path)) {
                let filter = format!("(subpath {})", quoted(&grant.path)?);
                if !kept.contains(&filter) {
                    kept.push(filter);
                }
            }
            // #1646: keep the bound store readable across outer Subtree denies while denying writes and leaving ancestors metadata-only.
            for grant in policy.grants.iter().filter(|g| object_store_grant(g, path)) {
                let filter = format!("(subpath {})", quoted(&grant.path)?);
                if !kept.contains(&filter) {
                    let _infallible = writeln!(out, "(deny {WRITE} {filter})");
                    kept.push(filter);
                }
                let mut ancestors: Vec<&Path> = grant
                    .path
                    .ancestors()
                    .skip(1)
                    .take_while(|ancestor| ancestor.starts_with(path))
                    .collect();
                ancestors.reverse();
                for ancestor in ancestors {
                    let literal = format!("(literal {})", quoted(ancestor)?);
                    if !kept.contains(&literal) {
                        let _infallible = writeln!(out, "(deny {DATA} {WRITE} {literal})");
                        kept.push(literal);
                    }
                }
            }
            let filter = format!("(subpath {})", quoted(path)?);
            let file = excluding(filter.clone(), &kept);
            (file, filter)
        }
        NeverGrantRule::Exact(path) => {
            rights = format!("{DATA} {WRITE}");
            let path = quoted(path)?;
            (
                format!("(literal {path})"),
                format!("(path-literal {path})"),
            )
        }
        NeverGrantRule::NamePrefix { dir, prefix } => {
            let pattern = name_pattern(dir, "", prefix)?;
            let file = format!("(regex #\"{pattern}\")");
            let socket = format!("(path-regex #\"{pattern}\")");
            let daemon = dir.join(rsi_common::identity::SOCKET_FILENAME);
            if *prefix == "daemon."
                && policy
                    .unix_sockets
                    .iter()
                    .any(|grant| grant.source == SOURCE_DAEMON_SOCKET && grant.path == daemon)
            {
                // #1614: only the launch's daemon endpoint keeps metadata and connect, never file contents.
                let path = quoted(&daemon)?;
                let _infallible = writeln!(out, "(deny {DATA} {WRITE} (literal {path}))");
                (
                    excluding(file, &[format!("(literal {path})")]),
                    excluding(socket, &[format!("(path-literal {path})")]),
                )
            } else {
                (file, socket)
            }
        }
        NeverGrantRule::NameContains { dir, needle } => {
            let pattern = name_pattern(dir, "[^/]*", needle)?;
            (
                format!("(regex #\"{pattern}\")"),
                format!("(path-regex #\"{pattern}\")"),
            )
        }
    };
    let _infallible = writeln!(out, "(deny {rights} {file})");
    let _infallible = writeln!(out, "(deny network-outbound (remote unix-socket {socket}))");
    Ok(())
}

fn socket_filter(socket: &SocketGrant) -> Result<String, String> {
    let kind = if socket.source == "system" {
        "subpath"
    } else {
        "path-literal"
    };
    Ok(format!("({kind} {})", quoted(&socket.path)?))
}

#[allow(clippy::missing_errors_doc)]
pub fn render(
    policy: &SessionFsPolicy,
    protected: &Protected,
    exec_allowlist: Option<&[ExecRule]>,
    hardened_git: bool,
) -> Result<String, String> {
    let mut out = String::from("(version 1)\n(allow default)\n");
    out.push_str("(deny file*)\n(allow file-read-metadata)\n");
    let _infallible = write!(out, "(allow {READ}");
    for path in SYSTEM_RO_LITERALS {
        let _infallible = write!(out, " (literal {})", quoted(Path::new(path))?);
    }
    for path in SYSTEM_RO {
        let _infallible = write!(out, " (subpath {})", quoted(Path::new(path))?);
    }
    let _infallible = write!(out, ")\n(allow {READ} file-write* file-ioctl");
    for path in SYSTEM_RW_FILES {
        let _infallible = write!(out, " (literal {})", quoted(Path::new(path))?);
    }
    let _infallible = write!(out, ")\n(allow {READ} file-write*");
    for path in SYSTEM_RW_TREES {
        let _infallible = write!(out, " (subpath {})", quoted(Path::new(path))?);
    }
    out.push_str(")\n");
    for grant in &policy.grants {
        allow(&mut out, grant)?;
    }
    out.push_str("(deny network-outbound (remote unix-socket))\n");
    out.push_str("(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n");
    for socket in &policy.unix_sockets {
        let _infallible = writeln!(
            out,
            "(allow network-outbound (remote unix-socket {}))",
            socket_filter(socket)?
        );
    }
    for grant in &policy.grants {
        if grant.access == FsAccess::Rw && OWN_SOCKET_SOURCES.contains(&grant.source.as_str()) {
            let _infallible = writeln!(
                out,
                "(allow network-outbound (remote unix-socket (subpath {})))",
                quoted(&grant.path)?
            );
        }
    }
    // #1618: hardened daemon git denies TCP/IP while keeping unix-socket rules working.
    if hardened_git {
        out.push_str("(deny network-outbound (remote ip))\n");
        out.push_str("(deny network-inbound (local ip))\n");
    }
    if let Some(allowed) = exec_allowlist {
        out.push_str("(deny process-exec*)\n");
        if !allowed.is_empty() {
            out.push_str("(allow process-exec*");
            for rule in allowed {
                let kind = if rule.subtree { "subpath" } else { "literal" };
                let _infallible = write!(out, " ({kind} {})", quoted(&rule.path)?);
            }
            out.push_str(")\n");
        }
    }
    out.push_str("(deny process-exec*");
    for path in EXEC_DENIED {
        let _infallible = write!(out, " (literal {})", quoted(Path::new(path))?);
    }
    out.push_str(")\n");
    // #1646: a bound object store is read-only git data and must never be executable.
    for grant in &policy.grants {
        if grant.source == SOURCE_SEED_OBJECT_STORE && grant.access == FsAccess::Ro {
            let _infallible = writeln!(
                out,
                "(deny process-exec* (subpath {}))",
                quoted(&grant.path)?
            );
        }
    }
    // #1618: hardened daemon git denies fork while keeping pthreads allowed.
    if hardened_git {
        out.push_str("(deny process-fork)\n");
    }
    out.push_str("(deny mach-lookup");
    for name in MACH_DENIED {
        let _infallible = write!(out, " (global-name \"{name}\")");
    }
    out.push_str(" (global-name-prefix \"com.apple.lsd.\"))\n");
    out.push_str("(deny appleevent-send)\n(deny ipc-posix-shm* ipc-posix-sem)\n");
    // #9789: Codex will not load its configuration unless it can synchronize preferences, which
    // needs cfprefsd's shared memory. With that readable cfprefsd answers this process, so its
    // values and writes are denied: only the provider's own managed domain is read. Hardened
    // daemon git needs none of this and keeps the shared memory denied.
    if !hardened_git {
        out.push_str("(deny user-preference-read user-preference-write)\n");
        let _infallible = writeln!(
            out,
            "(allow user-preference-read (preference-domain \"{MANAGED_PREFERENCES_DOMAIN}\"))"
        );
        let _infallible = writeln!(
            out,
            "(allow ipc-posix-shm-read-data (ipc-posix-name-prefix \"{PREFERENCES_SHM_PREFIX}\"))"
        );
    }
    out.push_str("(deny job-creation)\n(deny mach-priv-task-port)\n");
    out.push_str(
        "(deny signal (require-all (require-not (target self)) (require-not (target same-sandbox))))\n",
    );
    for exceptions_first in [true, false] {
        for rule in &protected.deny {
            let has_exceptions = matches!(rule, NeverGrantRule::Subtree { path, except }
                if !except.is_empty()
                    || policy
                        .grants
                        .iter()
                        .any(|g| turn_grant(g, path) || object_store_grant(g, path)));
            if has_exceptions == exceptions_first {
                deny_rule(&mut out, rule, policy)?;
            }
        }
    }
    for path in &protected.read_only {
        let _infallible = writeln!(out, "(deny {WRITE} (subpath {}))", quoted(path)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::worker_fs_isolation::FsGrant;

    fn grant(path: &str, access: FsAccess, source: &str) -> FsGrant {
        FsGrant {
            path: PathBuf::from(path),
            access,
            source: source.into(),
        }
    }

    fn fixture() -> (SessionFsPolicy, Protected) {
        let policy = SessionFsPolicy {
            grants: vec![
                grant("/opt", FsAccess::Ro, "system"),
                grant("/private/tmp/rsi-1611/h/.ssh", FsAccess::Ro, "ssh"),
                grant("/private/tmp/rsi-1611/ro", FsAccess::Ro, "extra"),
                grant("/private/tmp/rsi-1611/rw", FsAccess::Rw, "sandbox"),
            ],
            unix_sockets: vec![
                SocketGrant {
                    path: PathBuf::from("/private/tmp/rsi-1611/d.sock"),
                    source: "daemon_socket".into(),
                },
                SocketGrant {
                    path: PathBuf::from("/private/tmp/rsi-1611/sys"),
                    source: "system".into(),
                },
            ],
            refused: Vec::new(),
            residuals: vec!["daemon_socket_reachable".into()],
        };
        let protected = Protected {
            deny: vec![
                NeverGrantRule::Exact(PathBuf::from("/private/tmp/rsi-1611/h")),
                NeverGrantRule::Subtree {
                    path: PathBuf::from("/private/tmp/rsi-1611/rw/prot"),
                    except: Vec::new(),
                },
                NeverGrantRule::Subtree {
                    path: PathBuf::from("/private/tmp/rsi-1611/h/.ssh"),
                    except: vec![PathBuf::from("/private/tmp/rsi-1611/h/.ssh/config")],
                },
                NeverGrantRule::NamePrefix {
                    dir: PathBuf::from("/private/tmp/rsi-1611/rw"),
                    prefix: ".yarnrc",
                },
                NeverGrantRule::NameContains {
                    dir: PathBuf::from("/private/tmp/rsi-1611/rw"),
                    needle: ".db",
                },
            ],
            read_only: vec![PathBuf::from("/private/tmp/rsi-1611/ro/install")],
        };
        (policy, protected)
    }

    const GOLDEN: &str = r#"(version 1)
(allow default)
(deny file*)
(allow file-read-metadata)
(allow file-read* file-map-executable (literal "/") (subpath "/System") (subpath "/usr") (subpath "/bin") (subpath "/sbin") (subpath "/Library/Frameworks") (subpath "/Library/Developer/CommandLineTools") (subpath "/Applications/Xcode.app") (subpath "/Library/Preferences/com.apple.dt.Xcode.plist") (subpath "/private/etc") (subpath "/private/var/db/timezone") (subpath "/private/var/db/dyld") (subpath "/private/var/select") (subpath "/private/var/run/resolv.conf"))
(allow file-read* file-map-executable file-write* file-ioctl (literal "/dev/null") (literal "/dev/zero") (literal "/dev/random") (literal "/dev/urandom") (literal "/dev/tty") (literal "/dev/ptmx") (literal "/dev/dtracehelper"))
(allow file-read* file-map-executable file-write* (subpath "/dev/fd"))
(allow file-read* file-map-executable (subpath "/opt"))
(allow file-read* file-map-executable (subpath "/private/tmp/rsi-1611/h/.ssh"))
(allow file-read* file-map-executable (subpath "/private/tmp/rsi-1611/ro"))
(allow file-read* file-map-executable file-write* file-ioctl file-clone file-link (subpath "/private/tmp/rsi-1611/rw"))
(deny network-outbound (remote unix-socket))
(allow network-outbound (remote unix-socket (path-literal "/private/var/run/mDNSResponder")))
(allow network-outbound (remote unix-socket (path-literal "/private/tmp/rsi-1611/d.sock")))
(allow network-outbound (remote unix-socket (subpath "/private/tmp/rsi-1611/sys")))
(allow network-outbound (remote unix-socket (subpath "/private/tmp/rsi-1611/rw")))
(deny process-exec* (literal "/bin/launchctl") (literal "/usr/bin/launchctl") (literal "/usr/bin/open") (literal "/usr/bin/osascript"))
(deny mach-lookup (global-name "com.apple.coreservices.launchservicesd") (global-name "com.apple.coreservices.appleevents") (global-name-prefix "com.apple.lsd."))
(deny appleevent-send)
(deny ipc-posix-shm* ipc-posix-sem)
(deny user-preference-read user-preference-write)
(allow user-preference-read (preference-domain "com.openai.codex"))
(allow ipc-posix-shm-read-data (ipc-posix-name-prefix "apple.cfprefs."))
(deny job-creation)
(deny mach-priv-task-port)
(deny signal (require-all (require-not (target self)) (require-not (target same-sandbox))))
(deny file-write* file-ioctl file-clone file-link (subpath "/private/tmp/rsi-1611/h/.ssh/config"))
(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (require-all (subpath "/private/tmp/rsi-1611/h/.ssh") (require-not (subpath "/private/tmp/rsi-1611/h/.ssh/config"))))
(deny network-outbound (remote unix-socket (subpath "/private/tmp/rsi-1611/h/.ssh")))
(deny file-read-data file-read-xattr file-map-executable file-write* file-ioctl file-clone file-link (literal "/private/tmp/rsi-1611/h"))
(deny network-outbound (remote unix-socket (path-literal "/private/tmp/rsi-1611/h")))
(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (subpath "/private/tmp/rsi-1611/rw/prot"))
(deny network-outbound (remote unix-socket (subpath "/private/tmp/rsi-1611/rw/prot")))
(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (regex #"^/private/tmp/rsi-1611/rw/\.yarnrc"))
(deny network-outbound (remote unix-socket (path-regex #"^/private/tmp/rsi-1611/rw/\.yarnrc")))
(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (regex #"^/private/tmp/rsi-1611/rw/[^/]*\.db"))
(deny network-outbound (remote unix-socket (path-regex #"^/private/tmp/rsi-1611/rw/[^/]*\.db")))
(deny file-write* file-ioctl file-clone file-link (subpath "/private/tmp/rsi-1611/ro/install"))
"#;

    #[test]
    fn a_fixture_policy_renders_the_golden_profile_1611() {
        let (policy, protected) = fixture();
        assert_eq!(render(&policy, &protected, None, false).unwrap(), GOLDEN);
    }

    #[test]
    fn hardened_git_adds_only_fork_and_ip_denies_leaving_worker_policy_identical_1618() {
        let (policy, protected) = fixture();
        let worker = render(&policy, &protected, None, false).unwrap();
        assert_eq!(worker, GOLDEN);
        for rule in [
            "(deny process-fork)",
            "(deny network-outbound (remote ip))",
            "(deny network-inbound (local ip))",
        ] {
            assert!(!worker.contains(rule), "{rule} in worker profile");
        }
        let hardened = render(&policy, &protected, None, true).unwrap();
        for rule in [
            "(deny process-fork)\n",
            "(deny network-outbound (remote ip))\n",
            "(deny network-inbound (local ip))\n",
            "(deny network-outbound (remote unix-socket))\n",
            "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n",
            "(allow network-outbound (remote unix-socket (path-literal \"/private/tmp/rsi-1611/d.sock\")))\n",
        ] {
            assert!(hardened.contains(rule), "missing {rule} in:\n{hardened}");
        }
        assert_eq!(hardened.matches("(version 1)").count(), 1);
        let stripped = hardened
            .replace("(deny network-outbound (remote ip))\n", "")
            .replace("(deny network-inbound (local ip))\n", "")
            .replace("(deny process-fork)\n", "");
        // #9789: daemon git keeps every POSIX shared memory operation denied.
        let preferences = concat!(
            "(deny user-preference-read user-preference-write)\n",
            "(allow user-preference-read (preference-domain \"com.openai.codex\"))\n",
            "(allow ipc-posix-shm-read-data (ipc-posix-name-prefix \"apple.cfprefs.\"))\n",
        );
        assert!(!hardened.contains("preference"), "{hardened}");
        assert!(!hardened.contains("apple.cfprefs."), "{hardened}");
        assert_eq!(stripped, GOLDEN.replace(preferences, ""));
    }

    #[test]
    fn never_grant_denies_follow_every_grant_1611() {
        let (policy, protected) = fixture();
        let profile = render(&policy, &protected, None, false).unwrap();
        let last_grant = profile.rfind("(allow ").unwrap();
        let exception = profile.find("(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (require-all").unwrap();
        let absolute = profile.find("(deny file-read-data").unwrap();
        assert!(last_grant < exception && exception < absolute);
        assert!(profile.rfind("(deny network-outbound").unwrap() > last_grant);
    }

    #[test]
    fn empty_exec_allowlist_is_a_blanket_deny_1614() {
        let (policy, protected) = fixture();
        let profile = render(&policy, &protected, Some(&[]), false).unwrap();
        assert!(profile.contains("(deny process-exec*)\n"));
        assert!(!profile.contains("(allow process-exec*"));
    }

    #[test]
    fn overlapping_exceptions_never_restore_writes_or_override_denies_1614() {
        let (mut policy, mut protected) = fixture();
        policy.grants.push(grant("/data", FsAccess::Rw, "sandbox"));
        let published = PathBuf::from("/data/jobs/.published");
        let secret = published.join("secret");
        protected.deny.push(NeverGrantRule::Subtree {
            path: secret,
            except: vec![],
        });
        protected.deny.push(NeverGrantRule::Subtree {
            path: "/data/jobs".into(),
            except: vec![published.clone()],
        });
        protected.read_only.push(published.join("tool"));
        let profile = render(&policy, &protected, None, false).unwrap();
        let except = profile
            .find("(require-not (subpath \"/data/jobs/.published\"))")
            .unwrap();
        let hard = profile
            .find("(deny file-read* file-map-executable file-read-metadata file-write* file-ioctl file-clone file-link (subpath \"/data/jobs/.published/secret\"))")
            .unwrap();
        assert!(profile.rfind("(allow ").unwrap() < except && except < hard);
        assert!(profile.contains(&format!(
            "(deny {WRITE} (subpath \"/data/jobs/.published\"))"
        )));
        assert!(profile.ends_with(&format!(
            "(deny {WRITE} (subpath \"/data/jobs/.published/tool\"))\n"
        )));
    }

    #[test]
    fn only_private_socket_trees_and_the_assigned_turn_are_open_1614() {
        let policy = SessionFsPolicy {
            grants: vec![
                grant("/run/cc-socks", FsAccess::Rw, "messaging_socket_dir"),
                grant("/data/turns/inv", FsAccess::Rw, "daemon_owned"),
                grant("/data/turns/other", FsAccess::Rw, "extra"),
            ],
            unix_sockets: vec![SocketGrant {
                path: "/data/daemon.sock".into(),
                source: SOURCE_DAEMON_SOCKET.into(),
            }],
            ..Default::default()
        };
        let protected = Protected {
            deny: vec![
                NeverGrantRule::Subtree {
                    path: "/data/turns".into(),
                    except: vec![],
                },
                NeverGrantRule::NamePrefix {
                    dir: "/data".into(),
                    prefix: "daemon.",
                },
            ],
            read_only: vec![],
        };
        let profile = render(&policy, &protected, None, false).unwrap();
        assert!(!profile.contains("(remote unix-socket (subpath \"/run/cc-socks\")"));
        assert!(profile.contains("(require-not (subpath \"/data/turns/inv\"))"));
        assert!(!profile.contains("(require-not (subpath \"/data/turns/other\"))"));
        assert!(profile.contains("(require-not (literal \"/data/daemon.sock\"))"));
        assert!(profile.contains("(require-not (path-literal \"/data/daemon.sock\"))"));
    }

    #[test]
    fn root_patterns_have_one_slash_and_reject_ambiguous_escapes_1614() {
        assert_eq!(name_pattern(Path::new("/"), "", ".rc").unwrap(), r"^/\.rc");
        assert_eq!(
            name_pattern(Path::new("/"), "[^/]*", ".db").unwrap(),
            r"^/[^/]*\.db"
        );
        assert!(regex_escaped(r"a\b").is_err());
    }

    #[test]
    fn an_exec_allowlist_composes_into_the_one_profile_before_the_exec_denies_1611() {
        let (policy, protected) = fixture();
        let allowed = [
            ExecRule {
                path: PathBuf::from("/usr/bin/git"),
                subtree: false,
            },
            ExecRule {
                path: PathBuf::from("/Library/Developer/CommandLineTools/usr/libexec/git-core"),
                subtree: true,
            },
        ];
        let profile = render(&policy, &protected, Some(&allowed), false).unwrap();
        let composed = "(deny process-exec*)\n(allow process-exec* (literal \"/usr/bin/git\") (subpath \"/Library/Developer/CommandLineTools/usr/libexec/git-core\"))\n";
        let at = profile.find(composed).unwrap();
        assert!(
            at < profile
                .find("(deny process-exec* (literal \"/bin/launchctl\")")
                .unwrap()
        );
        assert_eq!(profile.matches("(version 1)").count(), 1);
    }

    #[test]
    fn a_path_seatbelt_cannot_name_is_refused_1611() {
        let (mut policy, protected) = fixture();
        policy
            .grants
            .push(grant("/private/tmp/a/../b", FsAccess::Ro, "extra"));
        assert!(render(&policy, &protected, None, false).is_err());
        let (mut policy, protected) = fixture();
        policy.grants.push(grant("relative", FsAccess::Ro, "extra"));
        assert!(render(&policy, &protected, None, false).is_err());
        let (mut policy, protected) = fixture();
        policy
            .grants
            .push(grant("/private/tmp/a\nb", FsAccess::Ro, "extra"));
        assert!(render(&policy, &protected, None, false).is_err());
        let (policy, mut protected) = fixture();
        protected.deny.push(NeverGrantRule::NamePrefix {
            dir: PathBuf::from("/private/tmp/q\"x"),
            prefix: "p",
        });
        assert!(render(&policy, &protected, None, false).is_err());
    }

    #[test]
    fn a_quote_in_a_literal_is_escaped_and_regex_metacharacters_are_escaped_1611() {
        assert_eq!(
            quoted(Path::new("/private/tmp/a\"b\\c")).unwrap(),
            "\"/private/tmp/a\\\"b\\\\c\""
        );
        assert_eq!(regex_escaped("/a.b+c(d)").unwrap(), "/a\\.b\\+c\\(d\\)");
    }

    #[test]
    fn the_macos_list_protects_the_harness_homes_logins_and_install_1611() {
        let home = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(home.path()).unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let machine = home.join(".rsi-seed/machine.toml");
        let origin = home.join("origin-bin");
        let protected = macos_protected(&anchors, &[machine.clone()], &[origin.clone()]);
        let subtree = |path: PathBuf| NeverGrantRule::Subtree {
            path,
            except: Vec::new(),
        };
        for name in MACOS_HOME_PROTECTED {
            assert!(protected.deny.contains(&subtree(home.join(name))), "{name}");
        }
        assert!(
            protected
                .deny
                .contains(&subtree(home.join(".rsi-seed/memory")))
        );
        assert!(protected.deny.contains(&subtree(machine)));
        assert!(protected.deny.contains(&NeverGrantRule::Subtree {
            path: home.join(".ssh"),
            except: vec![home.join(".ssh/config"), home.join(".ssh/known_hosts")],
        }));
        assert_eq!(
            protected.read_only,
            vec![home.join(".rsi-seed/install"), origin]
        );
        for name in MACOS_HOME_PROTECTED {
            let rule = subtree(home.join(name));
            assert_eq!(
                protected.deny.iter().filter(|r| **r == rule).count(),
                1,
                "{name}"
            );
        }
    }

    #[test]
    fn launchd_reachable_is_listed_once_beside_the_policy_residuals_1611() {
        let (policy, _) = fixture();
        let listed = residuals(&policy);
        assert_eq!(
            listed,
            vec![
                "daemon_socket_reachable".to_string(),
                RESIDUAL_LAUNCHD_REACHABLE.to_string()
            ]
        );
        let again = SessionFsPolicy {
            residuals: listed.clone(),
            ..policy
        };
        assert_eq!(residuals(&again), listed);
    }

    // #1646: verify seed_object_store Ro grants survive outer Subtree denies with metadata-only ancestors and denied writes/exec/siblings.
    #[test]
    fn seed_object_store_survives_outer_subtree_deny_with_metadata_only_ancestors_1646() {
        let home = PathBuf::from("/private/var/tmp/rsi-1646/seed-home");
        let stores = home.join("object-stores");
        let hash = stores.join("a".repeat(64));
        let repo = hash.join("repo");
        let objects = repo.join("objects");
        let sibling = stores.join("b".repeat(64)).join("repo/objects");
        let sandbox = home.join("sandboxes/session-1");
        let policy = SessionFsPolicy {
            grants: vec![
                grant(sandbox.to_str().unwrap(), FsAccess::Rw, "sandbox"),
                grant(
                    objects.to_str().unwrap(),
                    FsAccess::Ro,
                    SOURCE_SEED_OBJECT_STORE,
                ),
                grant(
                    sibling.to_str().unwrap(),
                    FsAccess::Rw,
                    SOURCE_SEED_OBJECT_STORE,
                ),
            ],
            ..SessionFsPolicy::default()
        };
        let protected = Protected {
            deny: vec![
                NeverGrantRule::Subtree {
                    path: home.clone(),
                    except: Vec::new(),
                },
                NeverGrantRule::Subtree {
                    path: stores.clone(),
                    except: vec![objects.clone()],
                },
            ],
            read_only: Vec::new(),
        };
        let profile = render(&policy, &protected, None, false).unwrap();

        let allow_store = format!("(allow {READ} (subpath \"{}\"))\n", objects.display());
        assert!(profile.contains(&allow_store), "{profile}");
        assert!(
            profile.contains(&format!(
                "(deny process-exec* (subpath \"{}\"))\n",
                objects.display()
            )),
            "{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(deny {WRITE} (subpath \"{}\"))\n",
                objects.display()
            )),
            "{profile}"
        );

        let outer_deny = format!(
            "(deny {READ} file-read-metadata {WRITE} (require-all (subpath \"{}\") (require-not (subpath \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\"))))\n",
            home.display(),
            objects.display(),
            home.display(),
            stores.display(),
            hash.display(),
            repo.display()
        );
        assert!(
            profile.contains(&outer_deny),
            "missing outer subtree deny with store + ancestor exclusions:\n{profile}"
        );

        let stores_deny = format!(
            "(deny {READ} file-read-metadata {WRITE} (require-all (subpath \"{}\") (require-not (subpath \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\")) (require-not (literal \"{}\"))))\n",
            stores.display(),
            objects.display(),
            stores.display(),
            hash.display(),
            repo.display()
        );
        assert!(
            profile.contains(&stores_deny),
            "missing object-stores subtree deny with store + ancestor exclusions:\n{profile}"
        );

        for ancestor in [&home, &stores, &hash, &repo] {
            assert!(
                profile.contains(&format!(
                    "(deny {DATA} {WRITE} (literal \"{}\"))\n",
                    ancestor.display()
                )),
                "missing metadata-only data/write deny for {}:\n{profile}",
                ancestor.display()
            );
        }

        assert!(
            !profile.contains(&format!(
                "(require-not (subpath \"{}\"))",
                sibling.display()
            )),
            "Rw seed_object_store sibling must never be subtracted from Subtree denies:\n{profile}"
        );
    }
}
