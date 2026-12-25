//! The command guard for the old harness's property (#9517).
//!
//! The custody scan, the kill guard and the fence once protected the harness's
//! home, sandboxes and units because those were this code's own names. The
//! seed has its own names now, so the old installation that runs beside it is
//! protected here by what it is: the explicit list of
//! [`crate::identity::old_harness`]. A shell command of a seed session is
//! refused when it starts inside that property, names a path inside it, or
//! changes a unit the old harness owns.
//!
//! What a text scan can see is a path or unit the command spells out: as
//! written, behind `~` or `$HOME`, relative to the working directory, through
//! `..` and through symlinks. It cannot see a path a command assembles while
//! it runs (a variable other than `HOME`, a `cd` in an earlier statement, the
//! output of another program) and it cannot tell whose process an exact PID
//! is. Those are the fence's to contain, not this guard's.

use crate::identity::old_harness::{self, Property};
use std::path::{Path, PathBuf};

/// The error code a tool reports with this refusal.
pub const ERROR_CODE: &str = "old_harness_property_refused";

/// `systemctl` verbs that read a unit and change nothing.
const UNIT_READ_VERBS: &[&str] = &[
    "status",
    "show",
    "cat",
    "is-active",
    "is-enabled",
    "is-failed",
    "list-units",
    "list-unit-files",
    "list-dependencies",
    "list-jobs",
    "list-timers",
    "list-sockets",
    "help",
];

/// Characters that end a word of a shell command for this scan.
fn is_word_break(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ';' | '&' | '|' | '(' | ')' | '<' | '>' | '"' | '\'' | '`' | '=' | ',' | '{' | '}'
        )
}

/// Characters a path name continues with, so that the seed's own home is not
/// read as the old one it is spelled after.
fn continues_a_name(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// [`command_refusal_in`] against this host's list and the user's home.
#[must_use]
pub fn command_refusal(command: &str, cwd: Option<&Path>) -> Option<String> {
    command_refusal_in(
        command,
        cwd,
        crate::identity::old_harness_property(),
        dirs::home_dir().as_deref(),
    )
}

/// `Some(reason)` when `cwd` lies inside `property`: a tool call that names no
/// path (a `Grep` or `Glob` with its path left out) works in the directory it
/// starts in.
#[must_use]
pub fn cwd_refusal_in(cwd: Option<&Path>, property: &Property) -> Option<String> {
    let cwd = std::path::absolute(cwd?).ok()?;
    let owner = property.owner_of(&cwd)?;
    Some(refusal(&format!(
        "it would run in {}, inside {}",
        cwd.display(),
        owner.display()
    )))
}

/// `Some(reason)` when `command`, run in `cwd`, starts inside `property`,
/// names a path inside it, or changes a unit the old harness owns.
#[must_use]
pub fn command_refusal_in(
    command: &str,
    cwd: Option<&Path>,
    property: &Property,
    home: Option<&Path>,
) -> Option<String> {
    let cwd = cwd.and_then(|cwd| std::path::absolute(cwd).ok());
    if let Some(cwd) = &cwd
        && let Some(owner) = property.owner_of(cwd)
    {
        return Some(refusal(&format!(
            "it would run in {}, inside {}",
            cwd.display(),
            owner.display()
        )));
    }
    if let Some((named, owner)) = named_path(command, cwd.as_deref(), property, home) {
        return Some(refusal(&format!(
            "it names {named}, inside {}",
            owner.display()
        )));
    }
    named_unit(command).map(|unit| refusal(&format!("it would change the unit {unit}")))
}

/// `Some(reason)` when the path `named`, as a file tool takes it (no shell
/// around it, relative to `cwd`), is inside `property`.
#[must_use]
pub fn path_refusal_in(
    named: &str,
    cwd: Option<&Path>,
    property: &Property,
    home: Option<&Path>,
) -> Option<String> {
    let cwd = cwd.and_then(|cwd| std::path::absolute(cwd).ok());
    let path = placed(named, cwd.as_deref(), home)?;
    let owner = property.owner_of(&path)?;
    Some(refusal(&format!(
        "it names {named}, inside {}",
        owner.display()
    )))
}

fn refusal(what: &str) -> String {
    format!(
        "seed refused this command (#9517): {what}, which belongs to the old harness. Its home, \
         sandboxes, repository checkout, build targets, units and processes are not the seed's: \
         a seed session does not read, change, prune or stop them. Work inside your own sandbox."
    )
}

/// The first path `command` spells out that lies inside `property`.
fn named_path(
    command: &str,
    cwd: Option<&Path>,
    property: &Property,
    home: Option<&Path>,
) -> Option<(String, PathBuf)> {
    // A root written out anywhere in the text, whatever surrounds it.
    for root in property.roots() {
        let text = root.to_string_lossy();
        let mut from = 0;
        while let Some(at) = command[from..].find(text.as_ref()) {
            let start = from + at;
            let end = start + text.len();
            let before = command[..start].chars().next_back();
            let after = command[end..].chars().next();
            let starts_a_path = before.is_none_or(|c| !continues_a_name(c) && c != '/');
            if starts_a_path && after.is_none_or(|c| !continues_a_name(c)) {
                return Some((text.into_owned(), root.clone()));
            }
            from = end;
        }
    }
    // Each word, read as a shell would place it (`${HOME}` is `$HOME`: braces end a word here).
    let command = command.replace("${HOME}", "$HOME");
    for word in command.split(is_word_break).filter(|word| !word.is_empty()) {
        // Each `:` piece is a word of its own and may carry an attached value too: the
        // `-/a/b` of `${VAR:-/a/b}`, the `-I/a/b` of `FLAGS=x:-I/a/b`.
        let pieces = std::iter::once(word)
            .chain(word.split(':'))
            .flat_map(|piece| std::iter::once(piece).chain(attached_values(piece)));
        for piece in pieces {
            let Some(path) = placed(piece, cwd, home) else {
                continue;
            };
            if let Some(owner) = property.owner_of(&path) {
                return Some((piece.to_string(), owner));
            }
        }
    }
    None
}

/// How many letters of an option cluster are tried as the start of a value.
const CLUSTER_LETTERS_TRIED: usize = 8;

/// The values that may be written against an option, each placed like any
/// other word (#9517):
/// - behind one option letter: `../x` of `-C../x`, `sub` of `-Csub`;
/// - behind a cluster of letters or a long name, where a path begins: `/a/b`
///   of `-cf/a/b` and of `-isystem/a/b`, `~/x` of `-cf~/x`, `../x` of
///   `-cf../x`, `$HOME/x` of `-so$HOME/x`;
/// - behind each letter of a cluster when the word holds a `/`: `rsi/x` of
///   `-cfrsi/x`.
///
/// A program reads only one of them as its value; the guard cannot know which
/// and asks about all.
fn attached_values(word: &str) -> Vec<&str> {
    let Some(rest) = word.strip_prefix('-') else {
        return Vec::new();
    };
    fn push<'a>(values: &mut Vec<&'a str>, value: &'a str) {
        if !value.is_empty() && !values.contains(&value) {
            values.push(value);
        }
    }
    let mut values: Vec<&str> = Vec::new();
    let trimmed = rest.trim_start_matches(|c: char| c == '-' || c.is_alphanumeric());
    if trimmed.starts_with(['/', '~', '$', '.']) {
        push(&mut values, trimmed);
    }
    let tried = if rest.contains('/') {
        CLUSTER_LETTERS_TRIED
    } else {
        1
    };
    let cluster = rest
        .char_indices()
        .take_while(|(_, c)| c.is_alphanumeric())
        .map(|(at, c)| at + c.len_utf8());
    for after in cluster.take(tried) {
        push(&mut values, &rest[after..]);
    }
    values
}

/// Where the shell word `word` points: behind `~` or `$HOME`, absolute, or
/// relative to `cwd`. An option's attached values are words of their own
/// ([`attached_values`]).
fn placed(word: &str, cwd: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(rest) = ["${HOME}", "$HOME", "~"]
        .iter()
        .find_map(|prefix| word.strip_prefix(prefix))
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
    {
        return Some(home?.join(rest.trim_start_matches('/')));
    }
    let path = Path::new(word);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    Some(cwd?.join(word))
}

/// The first unit of the old harness that a `systemctl` or `systemd-run`
/// statement of `command` would change or join.
fn named_unit(command: &str) -> Option<String> {
    for statement in command.split([';', '&', '|', '\n']) {
        let words: Vec<&str> = statement
            .split(is_word_break)
            .filter(|word| !word.is_empty())
            .collect();
        let Some(at) = words.iter().position(|word| {
            matches!(
                Path::new(word).file_name().and_then(|name| name.to_str()),
                Some("systemctl" | "systemd-run")
            )
        }) else {
            continue;
        };
        let joins = words[at].ends_with("systemd-run");
        let rest = &words[at + 1..];
        let reads_only = !joins
            && rest
                .iter()
                .find(|word| !word.starts_with('-'))
                .is_some_and(|verb| UNIT_READ_VERBS.contains(verb));
        if reads_only {
            continue;
        }
        if let Some(unit) = rest.iter().find(|word| old_harness::owns_unit(word)) {
            return Some((*unit).to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch tree outside every old harness home, with a stand-in user
    /// home that holds a stand-in old installation.
    struct Host {
        _scratch: tempfile::TempDir,
        home: PathBuf,
        property: Property,
    }

    fn host() -> Host {
        let scratch = tempfile::Builder::new()
            .prefix("seed-old-harness-guard-")
            .tempdir_in("/tmp")
            .expect("scratch");
        let home = scratch.path().canonicalize().expect("canonical").join("u");
        for dir in [
            ".rsi/sandboxes/aaaa",
            "rsi",
            ".rsi-seed/sandboxes/bbbb",
            "work",
        ] {
            std::fs::create_dir_all(home.join(dir)).expect("dir");
        }
        let property = Property::for_user_homes(std::slice::from_ref(&home));
        Host {
            _scratch: scratch,
            home,
            property,
        }
    }

    fn verdict(host: &Host, command: &str, cwd: &str) -> Option<String> {
        command_refusal_in(
            command,
            Some(&host.home.join(cwd)),
            &host.property,
            Some(&host.home),
        )
    }

    // #9517 blocker 1: what the custody scan lost when the sandbox base moved.
    #[test]
    fn a_command_that_names_an_old_sandbox_is_refused_however_it_is_spelled() {
        let host = host();
        let old = host.home.join(".rsi/sandboxes/aaaa");
        for command in [
            format!("git -C {} checkout -b x", old.display()),
            format!("git --git-dir={}/.git reset --hard", old.display()),
            "git -C ~/.rsi/sandboxes/aaaa commit -am x".to_string(),
            "cd $HOME/.rsi/sandboxes/aaaa && git push".to_string(),
            "cd ${HOME}/.rsi && ls".to_string(),
            "git -C ../.rsi/sandboxes/aaaa switch main".to_string(),
            "rm -rf ../.rsi-seed/../.rsi/sandboxes/aaaa/target".to_string(),
            "cat ~/.rsi/vault/x".to_string(),
            "sqlite3 ~/.rsi/rsi.db .tables".to_string(),
            "git -C ~/rsi reset --hard".to_string(),
            "rm -rf ~/.cargo/shared-target/debug/incremental".to_string(),
            "rm -rf /srv/rsi-build/build-targets/x".to_string(),
            "PATH=/usr/bin:~/.rsi/install ls".to_string(),
            // An option's value written against it, in each spelling.
            "git -C../.rsi/sandboxes/aaaa switch main".to_string(),
            "git -C~/.rsi/sandboxes/aaaa status".to_string(),
            "git -C$HOME/rsi log".to_string(),
            "cc -I/srv/rsi-build/include x.c".to_string(),
        ] {
            let reason = verdict(&host, &command, "work").unwrap_or_else(|| panic!("{command}"));
            assert!(reason.contains("#9517"), "{reason}");
        }
    }

    #[test]
    fn a_command_started_inside_the_old_property_is_refused_whatever_it_runs() {
        let host = host();
        assert!(verdict(&host, "git status", ".rsi/sandboxes/aaaa").is_some());
        assert!(verdict(&host, "ls", "rsi").is_some());
    }

    #[test]
    fn a_working_directory_inside_the_old_property_is_refused_by_itself() {
        let host = host();
        assert!(
            cwd_refusal_in(Some(&host.home.join(".rsi/sandboxes/aaaa")), &host.property).is_some()
        );
        assert!(cwd_refusal_in(Some(&host.home.join("rsi")), &host.property).is_some());
        assert_eq!(
            cwd_refusal_in(Some(&host.home.join("work")), &host.property),
            None
        );
        assert_eq!(cwd_refusal_in(None, &host.property), None);
    }

    // #9517 follow-up: a link whose target does not exist yet leads into the
    // old property the moment the target is created.
    #[test]
    fn a_dangling_symlink_into_the_old_property_is_followed() {
        let host = host();
        std::os::unix::fs::symlink(
            host.home.join(".rsi/not-there-yet"),
            host.home.join("work/dangling"),
        )
        .expect("symlink");
        assert!(verdict(&host, "touch dangling", "work").is_some());
        assert!(verdict(&host, "cp x dangling/inner", "work").is_some());
    }

    // #9517 repair round. Red at e45b13d9d0: only the text behind ONE option letter was read as
    // a value, so a cluster (`-cf`, `-so`) or a multi-letter option (`-isystem`) with a path
    // written against it named nothing the guard saw.
    #[test]
    fn a_path_written_against_a_cluster_or_a_long_short_option_is_seen() {
        let host = host();
        let home = host.home.display().to_string();
        for command in [
            format!("tar -cf{home}/.rsi/out.tar ."),
            format!("tar -xf{home}/.rsi/backup.tar"),
            format!("curl -so{home}/.rsi/out http://example.invalid/x"),
            "cc -isystem/srv/rsi-build/include x.c".to_string(),
            "tar -cf~/.rsi/out.tar .".to_string(),
            "tar -cf../.rsi/out.tar .".to_string(),
            "tar -cf$HOME/.rsi/out.tar .".to_string(),
            "tar -xzvf../rsi/src.tgz".to_string(),
            "cc --sysroot/srv/rsi-build/root x.c".to_string(),
        ] {
            assert!(verdict(&host, &command, "work").is_some(), "{command}");
        }
        // A relative value with no dot, from the user's home.
        assert!(verdict(&host, "tar -cfrsi/out.tar .", "").is_some());
        for command in [
            "tar -cf/tmp/out.tar .",
            "tar -cf../.rsi-seed/out.tar .",
            "tar -xzvf sub/a.tgz",
            "cc -isystem/usr/include x.c",
            "ls -la",
        ] {
            assert_eq!(verdict(&host, command, "work"), None, "{command}");
        }
    }

    // #9517, round 2. Red at 087d40e28b: `attached_values` was asked about the whole word only,
    // so the `-…` piece behind a colon was placed as a relative word and named nothing.
    #[test]
    fn a_value_behind_a_colon_piece_is_read_like_one_behind_a_word() {
        let host = host();
        let home = host.home.display().to_string();
        for command in [
            format!("cat ${{DB:-{home}/.rsi/rsi.db}}"),
            "rm -rf ${DIR:-/srv/rsi-build/x}".to_string(),
            "FLAGS=x:-I/srv/rsi-build/include make".to_string(),
            "cat ${DB:-~/.rsi/rsi.db}".to_string(),
            "cat ${DB:-../.rsi/rsi.db}".to_string(),
            "cat ${DB:-$HOME/rsi/Cargo.toml}".to_string(),
        ] {
            assert!(verdict(&host, &command, "work").is_some(), "{command}");
        }
        for command in [
            "cat ${DB:-/tmp/seed.db}",
            "cat ${DB:-../.rsi-seed/seed.db}",
            "FLAGS=x:-I/usr/include make",
            "echo ${NAME:-rsi}",
        ] {
            assert_eq!(verdict(&host, command, "work"), None, "{command}");
        }
    }

    // #9517 repair round. Red at e45b13d9d0: the property folded `..` before it followed a
    // link, so `link/..` behind `link -> ~/.rsi/sandboxes` was read as the working directory.
    #[test]
    fn dotdot_behind_a_symlink_into_the_old_property_is_seen() {
        let host = host();
        std::fs::write(host.home.join(".rsi/rsi.db"), b"db").expect("database");
        std::os::unix::fs::symlink(
            host.home.join(".rsi/sandboxes"),
            host.home.join("work/link"),
        )
        .expect("symlink");
        for command in [
            "cat link/../rsi.db",
            "rm -rf link/..",
            "sqlite3 link/../rsi.db .tables",
            "tar -cflink/../out.tar .",
        ] {
            assert!(verdict(&host, command, "work").is_some(), "{command}");
        }
        let work = host.home.join("work");
        for named in ["link/../rsi.db", "link/..", "./link/../vault/key"] {
            assert!(
                path_refusal_in(named, Some(&work), &host.property, Some(&host.home)).is_some(),
                "{named}"
            );
        }
        assert!(cwd_refusal_in(Some(&work.join("link/..")), &host.property).is_some());
        assert_eq!(
            path_refusal_in(
                "sub/../notes.txt",
                Some(&work),
                &host.property,
                Some(&host.home)
            ),
            None
        );
    }

    #[test]
    fn a_symlink_into_the_old_property_is_followed() {
        let host = host();
        std::os::unix::fs::symlink(
            host.home.join(".rsi/sandboxes"),
            host.home.join("work/link"),
        )
        .expect("symlink");
        assert!(verdict(&host, "git -C link/aaaa checkout x", "work").is_some());
    }

    #[test]
    fn an_old_home_under_another_name_is_recognised_by_what_it_holds() {
        let host = host();
        let moved = host.home.join("elsewhere");
        std::fs::create_dir_all(moved.join("sandboxes/cccc")).expect("dir");
        std::fs::write(moved.join("rsi.db"), b"").expect("marker");
        assert!(
            verdict(
                &host,
                "git -C ~/elsewhere/sandboxes/cccc checkout x",
                "work"
            )
            .is_some()
        );
    }

    #[test]
    fn the_seeds_own_home_and_an_ordinary_tree_are_not_the_old_harnesss() {
        let host = host();
        let seed = host.home.join(".rsi-seed/sandboxes/bbbb");
        for command in [
            format!("git -C {} status", seed.display()),
            "ls ~/.rsi-seed".to_string(),
            "ls ~".to_string(),
            "git -C ~/rsi-seed status".to_string(),
            "cargo build --target-dir /srv/rsi-build-2".to_string(),
            "git status && ls .rsi/project.toml".to_string(),
            "echo rsi.db".to_string(),
            "git -Csub status".to_string(),
            "tar -xzf a.tgz".to_string(),
            "ls -la".to_string(),
        ] {
            assert_eq!(verdict(&host, &command, "work"), None, "{command}");
        }
        assert_eq!(
            verdict(&host, "git status", ".rsi-seed/sandboxes/bbbb"),
            None
        );
    }

    #[test]
    fn changing_a_unit_of_the_old_harness_is_refused_and_reading_one_is_not() {
        let host = host();
        for command in [
            "systemctl --user stop rsid.service",
            "systemctl --user restart rsid",
            "systemctl --user kill rsi-worker-1234.scope",
            "systemctl --user set-property rsi-workers.slice MemoryMax=1G",
            "/usr/bin/systemctl --user -s KILL kill rsi-job-9.service",
            "systemd-run --user --scope --slice=rsi-workers.slice sleep 1",
            "systemd-run --user -p PartOf=rsid.service true",
            "true; systemctl --user stop rsi.slice",
        ] {
            assert!(verdict(&host, command, "work").is_some(), "{command}");
        }
        for command in [
            "systemctl --user status rsid.service",
            "systemctl --user show rsi-workers.slice -p MemoryMax",
            "systemctl --user stop seed-workers.slice",
            "systemctl --user stop seedd.service; echo rsid.service",
            "systemd-run --user --scope --slice=seed-workers.slice sleep 1",
            "systemctl --user stop rsync.service",
        ] {
            assert_eq!(verdict(&host, command, "work"), None, "{command}");
        }
    }
}
