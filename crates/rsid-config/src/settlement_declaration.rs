//! The per-project declaration of regenerable ignored output for
//! source-worktree settlement (hub #6663, follow-up of #6659): its type,
//! bounds, parser and the nested-repository look. Store-free; the observer
//! in `rsid-store` (`sandbox::git_worktree`) reads the committed profile and
//! applies it. Moved below the store so `rsid-store` stays under its
//! crate-size ceiling.
//!
//! A project declares the collapsed ignored directories its own build leaves
//! behind in the `[settlement]` table of `.rsi/project.toml`:
//!
//! ```toml
//! [settlement]
//! build_output = ["build", "src-tauri/gen"]
//! install_directories = ["frontend/node_modules"]
//! ```
//!
//! A missing, oversized, unreadable or invalid declaration reads as the empty
//! one: fewer records are accepted, so the root is dirty and retained, never
//! more deletable than the built-in records alone.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// The profile path the declaration is read from (the same file the
/// `rsid-jobs` project profile parses).
pub const SETTLEMENT_PROFILE_PATH: &str = rsi_common::identity::PROJECT_PROFILE_PATH;

/// At most this many paths per list.
pub const MAX_SETTLEMENT_PATHS: usize = 32;
/// At most this many bytes per declared path.
pub const MAX_SETTLEMENT_PATH_BYTES: usize = 200;

/// `[settlement]` of `.rsi/project.toml`. Paths are repository-relative with
/// `/` separators and no trailing slash.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SettlementDeclaration {
    /// Directories Git reports as the collapsed ignored record `!! <path>/`
    /// that the project's build regenerates. Everything below one is treated
    /// as regenerable.
    #[serde(default)]
    pub build_output: Vec<String>,
    /// Dependency installs: a real directory (`<path>/`) or a symlink to a
    /// sibling's install (`<path>`), each only when `lstat` agrees.
    #[serde(default)]
    pub install_directories: Vec<String>,
}

impl SettlementDeclaration {
    /// The declaration with no records.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.build_output.is_empty() && self.install_directories.is_empty()
    }

    /// Refuse a declaration the observer would not honor: more than
    /// [`MAX_SETTLEMENT_PATHS`] paths in a list, or a path that is not a
    /// plain repository-relative name.
    ///
    /// # Errors
    /// The detail names the list, the offending value and the rule.
    pub fn validate(&self) -> std::result::Result<(), String> {
        for (field, paths) in [
            ("build_output", &self.build_output),
            ("install_directories", &self.install_directories),
        ] {
            if paths.len() > MAX_SETTLEMENT_PATHS {
                return Err(format!(
                    "settlement.{field}: more than {MAX_SETTLEMENT_PATHS} paths"
                ));
            }
            for path in paths {
                declared_path(path).map_err(|why| format!("settlement.{field} {path:?}: {why}"))?;
            }
        }
        Ok(())
    }

    /// The collapsed directory records (`!! <path>/`) of `build_output`.
    pub fn build_output_contains(&self, record_path: &[u8]) -> bool {
        record_path
            .strip_suffix(b"/")
            .is_some_and(|path| self.build_output.iter().any(|d| d.as_bytes() == path))
    }

    pub fn install_directories(&self) -> impl Iterator<Item = &str> {
        self.install_directories.iter().map(String::as_str)
    }

    /// Verdict for one ignored `!!` record against the built-in records plus
    /// this declaration; `None` when the record is neither (the caller keeps
    /// judging it). `builtin_dirs` are exact records (a trailing-slash record
    /// is a directory); `builtin_installs` are install directories. Every
    /// accepted directory is retained when it holds a nested repository
    /// ([`holds_nested_repository`]). An install is accepted as a real
    /// directory (`<path>/`) or a symlink (`<path>`) only when a no-follow
    /// `lstat` agrees with the record's form.
    pub fn accepts_record<'a>(
        &self,
        root: &Path,
        path: &[u8],
        mut builtin_dirs: impl Iterator<Item = &'a [u8]>,
        builtin_installs: &[&str],
    ) -> Option<bool> {
        let unnested = |relative: &[u8]| {
            std::str::from_utf8(relative)
                .is_ok_and(|relative| !holds_nested_repository(&root.join(relative)))
        };
        if builtin_dirs.any(|record| record == path) || self.build_output_contains(path) {
            return Some(path.strip_suffix(b"/").is_none_or(unnested));
        }
        let installs = builtin_installs
            .iter()
            .copied()
            .chain(self.install_directories());
        for install in installs {
            let directory = match path.strip_suffix(b"/") {
                Some(trimmed) if trimmed == install.as_bytes() => true,
                None if path == install.as_bytes() => false,
                _ => continue,
            };
            return Some(
                std::fs::symlink_metadata(root.join(install)).is_ok_and(|meta| {
                    let file_type = meta.file_type();
                    if directory {
                        file_type.is_dir() && !holds_nested_repository(&root.join(install))
                    } else {
                        file_type.is_symlink()
                    }
                }),
            );
        }
        None
    }
}

/// A plain repository-relative directory name: no empty, `.`, `..`, `.git`,
/// `.rsi` or `.rsi-tmp` component, no leading or trailing `/`, no backslash,
/// control character or glob metacharacter.
fn declared_path(path: &str) -> std::result::Result<(), &'static str> {
    if path.is_empty() || path.len() > MAX_SETTLEMENT_PATH_BYTES {
        return Err("empty or longer than 200 bytes");
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err("must be relative with no leading or trailing slash");
    }
    if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | '*' | '?' | '[' | ']' | '!'))
    {
        return Err("contains a control, backslash or glob character");
    }
    if path.split('/').any(|part| {
        matches!(
            part,
            "" | "."
                | ".."
                | ".git"
                | rsi_common::identity::PROJECT_CONFIG_DIR_NAME
                | rsi_common::identity::SESSION_TEMP_DIR_NAME
        )
    }) {
        return Err("has an empty, `.`, `..`, `.git`, `.rsi` or `.rsi-tmp` component");
    }
    Ok(())
}

/// Parse the declaration out of `.rsi/project.toml` text. `version = 1` is
/// required; every other table is the project profile's to validate. Any
/// failure is `None` (read as no declaration).
pub fn parse_declaration(text: &str) -> Option<SettlementDeclaration> {
    let value: toml::Value = toml::from_str(text).ok()?;
    if value.get("version").and_then(toml::Value::as_integer) != Some(1) {
        return None;
    }
    let declaration: SettlementDeclaration = match value.get("settlement") {
        None => return None,
        Some(table) => table.clone().try_into().ok()?,
    };
    declaration.validate().ok()?;
    Some(declaration)
}

/// Directories read when looking for a nested repository below a listed
/// directory: the listed directory and its immediate subdirectories.
const NESTED_REPOSITORY_MAX_ENTRIES: usize = 4_096;

/// True when `directory` (the listed directory, a real one) or any of its
/// immediate subdirectories holds a `.git` entry, or the bounded look could
/// not finish (fail closed). Git reports a collapsed ignored directory as one
/// `!!` record without looking inside, so a nested clone with unpushed commits
/// below it would otherwise go with the worktree. Deeper nesting is not
/// searched: everything below a listed directory is declared regenerable.
pub fn holds_nested_repository(directory: &Path) -> bool {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        // Nothing there, so nothing to lose.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let mut seen = 0usize;
    for entry in entries {
        seen += 1;
        let Ok(entry) = entry else { return true };
        if seen > NESTED_REPOSITORY_MAX_ENTRIES {
            return true;
        }
        if entry.file_name() == ".git" {
            return true;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir())
            && std::fs::symlink_metadata(entry.path().join(".git")).is_ok()
        {
            return true;
        }
    }
    false
}

/// The declaration committed at the repository's `HEAD` (the canonical
/// checkout of the repository being settled). `run_git` runs one bounded Git
/// command in that repository and returns its stdout, `None` on any failure.
/// Three Git reads; the blob is refused unless it is a regular file. Every
/// problem reads as the empty declaration.
pub fn read_committed_declaration(
    run_git: impl Fn(&[&str]) -> Option<Vec<u8>>,
) -> SettlementDeclaration {
    let read = || {
        let tip = run_git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
        let tip = String::from_utf8(tip).ok()?;
        let tip = tip.trim();
        if tip.len() != 40 || !tip.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let listing = run_git(&["ls-tree", tip, "--", SETTLEMENT_PROFILE_PATH])?;
        let listing = String::from_utf8(listing).ok()?;
        let mut fields = listing.lines().next()?.split_whitespace();
        let (Some("100644" | "100755"), Some("blob"), Some(blob)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return None;
        };
        let bytes = run_git(&["cat-file", "blob", blob])?;
        parse_declaration(std::str::from_utf8(&bytes).ok()?)
    };
    read().unwrap_or_default()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_serialized_declaration_parses_back_unchanged_7829() {
        let declaration = SettlementDeclaration {
            build_output: vec!["build".into(), "src-tauri/gen".into()],
            install_directories: vec!["frontend/node_modules".into()],
        };
        let table = toml::to_string(&declaration).unwrap();
        let profile = format!("version = 1\n[settlement]\n{table}");
        assert_eq!(parse_declaration(&profile), Some(declaration));
    }

    /// Hub #6663: only a `version = 1` profile with a valid `[settlement]`
    /// table yields records; every other shape reads as no declaration.
    #[test]
    fn parse_requires_version_one_and_a_valid_table_6663() {
        let parsed = parse_declaration(
            "version = 1\n[recipes.test]\nrunner = 'go'\n[settlement]\nbuild_output = ['build']\n",
        )
        .expect("declaration");
        assert_eq!(parsed.build_output, ["build"]);
        for text in [
            "[settlement]\nbuild_output = ['build']\n",
            "version = 2\n[settlement]\nbuild_output = ['build']\n",
            "version = 1\n",
            "version = 1\n[settlement]\nbuild_output = ['../build']\n",
            "version = 1\n[settlement]\nbuild_output = 'build'\n",
            "version = 1\n[settlement]\nextra = ['build']\n",
            "not toml = = =",
        ] {
            assert_eq!(parse_declaration(text), None, "{text:?}");
        }
        let many = SettlementDeclaration {
            build_output: (0..=MAX_SETTLEMENT_PATHS)
                .map(|n| format!("d{n}"))
                .collect(),
            install_directories: Vec::new(),
        };
        assert!(many.validate().is_err(), "more than the path bound");
    }

    /// Hub #6663: a declared directory matches only Git's exact collapsed
    /// record of that path, never a nested or symlink form.
    #[test]
    fn build_output_matches_only_the_exact_collapsed_record_6663() {
        let declaration = SettlementDeclaration {
            build_output: vec!["build".into(), "app/gen".into()],
            install_directories: Vec::new(),
        };
        assert!(declaration.build_output_contains(b"build/"));
        assert!(declaration.build_output_contains(b"app/gen/"));
        for record in [&b"build"[..], b"x/build/", b"build/out", b"app/", b"gen/"] {
            assert!(
                !declaration.build_output_contains(record),
                "{}",
                String::from_utf8_lossy(record)
            );
        }
    }

    /// Hub #6663: a nested repository in the listed directory or an
    /// immediate subdirectory is found; an unreadable or oversized directory
    /// fails closed; a missing one holds nothing.
    #[test]
    fn nested_repository_look_covers_two_levels_and_fails_closed_6663() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let listed = temp.path().join("build");
        assert!(!holds_nested_repository(&listed), "missing directory");
        std::fs::create_dir_all(listed.join("debug/deps")).expect("output");
        std::fs::write(listed.join("debug/out"), "generated\n").expect("output");
        assert!(!holds_nested_repository(&listed), "plain output");

        std::fs::create_dir_all(listed.join("debug/deps/.git")).expect("deep git");
        assert!(
            !holds_nested_repository(&listed),
            "deeper nesting is outside the documented look"
        );
        std::fs::remove_dir_all(listed.join("debug/deps/.git")).expect("remove deep git");

        std::fs::write(listed.join("debug/.git"), "gitdir: elsewhere\n").expect("gitlink");
        assert!(holds_nested_repository(&listed), "child gitlink file");
        std::fs::remove_file(listed.join("debug/.git")).expect("remove gitlink");

        std::fs::create_dir_all(listed.join(".git")).expect("own git");
        assert!(
            holds_nested_repository(&listed),
            "listed directory is a repository"
        );
        std::fs::remove_dir_all(listed.join(".git")).expect("remove own git");

        for n in 0..=NESTED_REPOSITORY_MAX_ENTRIES {
            std::fs::write(listed.join(format!("f{n}")), "").expect("entry");
        }
        assert!(
            holds_nested_repository(&listed),
            "oversized directory fails closed"
        );

        let not_a_directory = temp.path().join("file");
        std::fs::write(&not_a_directory, "").expect("file");
        assert!(
            holds_nested_repository(&not_a_directory),
            "unreadable fails closed"
        );
    }

    const TIP: &str = "0123456789abcdef0123456789abcdef01234567";
    const BLOB: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const PROFILE: &str = "version = 1\n[settlement]\nbuild_output = ['build']\ninstall_directories = ['node_modules']\n";

    fn declaration(build_output: &[&str], install_directories: &[&str]) -> SettlementDeclaration {
        SettlementDeclaration {
            build_output: build_output.iter().map(|s| (*s).to_owned()).collect(),
            install_directories: install_directories
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }

    /// A fake Git: each of the three reads answers from its own slot, and the
    /// arguments of every call are recorded in order.
    struct FakeGit {
        tip: Option<Vec<u8>>,
        listing: Option<Vec<u8>>,
        blob: Option<Vec<u8>>,
        calls: std::cell::RefCell<Vec<Vec<String>>>,
    }

    impl FakeGit {
        fn valid(profile: &str) -> Self {
            Self {
                tip: Some(format!("{TIP}\n").into_bytes()),
                listing: Some(
                    format!("100644 blob {BLOB}\t{SETTLEMENT_PROFILE_PATH}\n").into_bytes(),
                ),
                blob: Some(profile.as_bytes().to_vec()),
                calls: std::cell::RefCell::default(),
            }
        }

        fn with_listing(mut self, mode_and_kind: &str) -> Self {
            self.listing =
                Some(format!("{mode_and_kind} {BLOB}\t{SETTLEMENT_PROFILE_PATH}\n").into_bytes());
            self
        }

        fn read(&self) -> SettlementDeclaration {
            read_committed_declaration(|args| {
                self.calls
                    .borrow_mut()
                    .push(args.iter().map(|a| (*a).to_owned()).collect());
                match args.first().copied() {
                    Some("rev-parse") => self.tip.clone(),
                    Some("ls-tree") => self.listing.clone(),
                    Some("cat-file") => self.blob.clone(),
                    _ => None,
                }
            })
        }
    }

    /// Hub #6714: a committed regular-file profile with a valid declaration
    /// is read through exactly the three documented Git reads.
    #[test]
    fn committed_declaration_is_read_through_three_git_reads_6714() {
        let git = FakeGit::valid(PROFILE);
        assert_eq!(git.read(), declaration(&["build"], &["node_modules"]));
        let expected: Vec<Vec<String>> = vec![
            vec!["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            vec!["ls-tree", TIP, "--", SETTLEMENT_PROFILE_PATH],
            vec!["cat-file", "blob", BLOB],
        ]
        .into_iter()
        .map(|call| call.into_iter().map(String::from).collect())
        .collect();
        assert_eq!(*git.calls.borrow(), expected);

        let executable = FakeGit::valid(PROFILE).with_listing("100755 blob");
        assert_eq!(
            executable.read(),
            declaration(&["build"], &["node_modules"])
        );
    }

    /// Hub #6714: every failure of the committed read is the empty
    /// declaration, and a failed read stops before the later reads.
    #[test]
    fn committed_declaration_failures_read_as_empty_6714() {
        let mut cases: Vec<(&str, FakeGit)> = Vec::new();
        let mut no_tip = FakeGit::valid(PROFILE);
        no_tip.tip = None;
        cases.push(("rev-parse fails", no_tip));
        let mut no_listing = FakeGit::valid(PROFILE);
        no_listing.listing = None;
        cases.push(("ls-tree fails", no_listing));
        let mut no_blob = FakeGit::valid(PROFILE);
        no_blob.blob = None;
        cases.push(("cat-file fails", no_blob));
        for (name, tip) in [
            ("short tip", &TIP[..39]),
            ("long tip", "0123456789abcdef0123456789abcdef012345678"),
            ("non-hex tip", "g123456789abcdef0123456789abcdef01234567"),
            ("empty tip", ""),
        ] {
            let mut git = FakeGit::valid(PROFILE);
            git.tip = Some(tip.as_bytes().to_vec());
            cases.push((name, git));
        }
        let mut non_utf8_tip = FakeGit::valid(PROFILE);
        non_utf8_tip.tip = Some(vec![0xff; 40]);
        cases.push(("non-UTF-8 tip", non_utf8_tip));
        for (name, mode) in [
            ("symlink", "120000 blob"),
            ("submodule", "160000 commit"),
            ("tree", "040000 tree"),
            ("group-writable file", "100664 blob"),
        ] {
            cases.push((name, FakeGit::valid(PROFILE).with_listing(mode)));
        }
        let mut empty_listing = FakeGit::valid(PROFILE);
        empty_listing.listing = Some(Vec::new());
        cases.push(("profile absent from the tree", empty_listing));
        let mut non_utf8_listing = FakeGit::valid(PROFILE);
        non_utf8_listing.listing = Some(vec![0xff, 0xfe]);
        cases.push(("non-UTF-8 listing", non_utf8_listing));
        let mut non_utf8_blob = FakeGit::valid(PROFILE);
        non_utf8_blob.blob = Some(vec![0xff, 0xfe, 0xfd]);
        cases.push(("non-UTF-8 blob", non_utf8_blob));
        cases.push((
            "invalid TOML blob",
            FakeGit::valid("version = 1\n[settlement\nbuild_output = ["),
        ));
        cases.push((
            "invalid declaration",
            FakeGit::valid("version = 1\n[settlement]\nbuild_output = ['../build']\n"),
        ));
        cases.push((
            "profile without a settlement table",
            FakeGit::valid("version = 1\n"),
        ));
        for (name, git) in cases {
            let read = git.read();
            assert_eq!(read, SettlementDeclaration::default(), "{name}");
            assert!(read.is_empty(), "{name}");
        }

        let mut no_tip = FakeGit::valid(PROFILE);
        no_tip.tip = None;
        no_tip.read();
        assert_eq!(no_tip.calls.borrow().len(), 1, "stops after the failed tip");
        let mut empty_listing = FakeGit::valid(PROFILE);
        empty_listing.listing = Some(Vec::new());
        empty_listing.read();
        assert_eq!(
            empty_listing.calls.borrow().len(),
            2,
            "no blob read without a regular-file listing"
        );
    }

    fn accepts(
        declaration: &SettlementDeclaration,
        root: &Path,
        path: &[u8],
        builtin_dirs: &[&[u8]],
        builtin_installs: &[&str],
    ) -> Option<bool> {
        declaration.accepts_record(root, path, builtin_dirs.iter().copied(), builtin_installs)
    }

    /// Hub #6714: a built-in or declared directory record is accepted unless
    /// the directory holds a nested repository in itself or one level below;
    /// a record that names neither is left to the caller.
    #[test]
    fn directory_records_are_accepted_unless_they_hold_a_repository_6714() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path();
        let none = declaration(&[], &[]);
        let declared = declaration(&["out/gen"], &[]);

        // A missing directory holds nothing to lose.
        assert_eq!(accepts(&declared, root, b"out/gen/", &[], &[]), Some(true));
        std::fs::create_dir_all(root.join("target/debug")).expect("target");
        std::fs::create_dir_all(root.join("out/gen/sub")).expect("declared output");

        assert_eq!(
            accepts(&none, root, b"target/", &[b"target/"], &[]),
            Some(true)
        );
        assert_eq!(accepts(&declared, root, b"out/gen/", &[], &[]), Some(true));
        // A built-in record without a trailing slash is not a directory:
        // accepted with no look inside.
        assert_eq!(accepts(&none, root, b"stamp", &[b"stamp"], &[]), Some(true));

        std::fs::create_dir_all(root.join("target/.git")).expect("own repository");
        assert_eq!(
            accepts(&none, root, b"target/", &[b"target/"], &[]),
            Some(false)
        );
        std::fs::remove_dir_all(root.join("target/.git")).expect("remove repository");
        std::fs::write(root.join("target/debug/.git"), "gitdir: x\n").expect("gitlink");
        assert_eq!(
            accepts(&none, root, b"target/", &[b"target/"], &[]),
            Some(false)
        );

        std::fs::create_dir_all(root.join("out/gen/sub/.git")).expect("child repository");
        assert_eq!(accepts(&declared, root, b"out/gen/", &[], &[]), Some(false));
        std::fs::remove_dir_all(root.join("out/gen/sub/.git")).expect("remove repository");
        std::fs::create_dir_all(root.join("out/gen/.git")).expect("own repository");
        assert_eq!(accepts(&declared, root, b"out/gen/", &[], &[]), Some(false));

        // Not a built-in record and not declared: the caller keeps judging.
        for path in [&b"other/"[..], b"target", b"out/", b"out/gen", b""] {
            assert_eq!(
                accepts(&declared, root, path, &[b"target/"], &[]),
                None,
                "{}",
                String::from_utf8_lossy(path)
            );
        }
    }

    /// Hub #6714: a directory record whose bytes are not UTF-8 cannot be
    /// checked for a nested repository, so it is refused, not accepted.
    #[test]
    fn non_utf8_directory_record_is_refused_6714() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let record: &[u8] = b"b\xffd/";
        assert_eq!(
            accepts(&declaration(&[], &[]), temp.path(), record, &[record], &[]),
            Some(false)
        );
    }

    /// Hub #6714: an install is accepted as `<path>/` only for a real
    /// directory without a nested repository, and as `<path>` only for a
    /// symlink; a missing install is refused; built-in installs behave like
    /// declared ones.
    #[test]
    fn install_records_must_match_what_lstat_finds_6714() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path();
        let declared = declaration(&[], &["deps"]);
        let none = declaration(&[], &[]);

        // Missing: both forms refused.
        assert_eq!(accepts(&declared, root, b"deps/", &[], &[]), Some(false));
        assert_eq!(accepts(&declared, root, b"deps", &[], &[]), Some(false));

        std::fs::create_dir(root.join("deps")).expect("install");
        std::fs::write(root.join("deps/pkg"), "x").expect("package");
        assert_eq!(accepts(&declared, root, b"deps/", &[], &[]), Some(true));
        // A real directory is not the symlink form.
        assert_eq!(accepts(&declared, root, b"deps", &[], &[]), Some(false));
        // The built-in install list is judged the same way.
        assert_eq!(accepts(&none, root, b"deps/", &[], &["deps"]), Some(true));
        assert_eq!(accepts(&none, root, b"deps", &[], &["deps"]), Some(false));

        std::fs::create_dir(root.join("deps/pkg-repo")).expect("package repository");
        std::fs::create_dir(root.join("deps/pkg-repo/.git")).expect("nested repository");
        assert_eq!(accepts(&declared, root, b"deps/", &[], &[]), Some(false));
        std::fs::remove_dir_all(root.join("deps/pkg-repo")).expect("remove repository");
        std::fs::create_dir(root.join("deps/.git")).expect("own repository");
        assert_eq!(accepts(&declared, root, b"deps/", &[], &[]), Some(false));

        // A regular file is neither a directory nor a symlink.
        std::fs::write(root.join("file"), "x").expect("file");
        let file = declaration(&[], &["file"]);
        assert_eq!(accepts(&file, root, b"file/", &[], &[]), Some(false));
        assert_eq!(accepts(&file, root, b"file", &[], &[]), Some(false));

        // A record that matches no install is left to the caller.
        assert_eq!(accepts(&declared, root, b"elsewhere/", &[], &[]), None);
        assert_eq!(accepts(&declared, root, b"elsewhere", &[], &[]), None);
        assert_eq!(accepts(&declared, root, b"deps/sub/", &[], &[]), None);
    }

    /// Hub #6714: a symlink install is accepted in the `<path>` form and
    /// refused in the `<path>/` form, whether it dangles or points at a
    /// directory.
    #[cfg(unix)]
    #[test]
    fn symlink_installs_are_accepted_only_without_a_trailing_slash_6714() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path();
        let declared = declaration(&[], &["linked", "dangling"]);
        std::fs::create_dir(root.join("sibling")).expect("sibling install");
        std::os::unix::fs::symlink(root.join("sibling"), root.join("linked")).expect("symlink");
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).expect("symlink");

        for name in [&b"linked"[..], b"dangling"] {
            assert_eq!(
                accepts(&declared, root, name, &[], &[]),
                Some(true),
                "{} as a symlink",
                String::from_utf8_lossy(name)
            );
            let mut as_directory = name.to_vec();
            as_directory.push(b'/');
            assert_eq!(
                accepts(&declared, root, &as_directory, &[], &[]),
                Some(false),
                "{} as a directory",
                String::from_utf8_lossy(name)
            );
        }
    }
}
