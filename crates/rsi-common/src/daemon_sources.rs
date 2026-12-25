//! Shared source inventory for daemon scans and test-impact selection (#4240).
//!
//! This includes every workspace `rsid-*` crate, including store-free leaves.
//! It is a source inventory, not the narrower store dependency authority
//! allowlist (`DAEMON_FAMILY` in `rsid/tests/it/store_crate_seal.rs`).

use std::path::{Path, PathBuf};

/// Crate directories under `crates/`. Add a new daemon crate here once so all
/// source scans follow code moved out of `rsid`.
pub const DAEMON_SOURCE_PACKAGES: &[&str] = &[
    "rsid",
    "rsid-store",
    "rsid-core",
    "rsid-config",
    "rsid-remote-read",
    "rsid-harness",
    "rsid-leaf",
    "rsid-ops",
    "rsid-jobs",
    "rsid-providers",
    "rsid-topology",
    "rsid-store-archive",
    "rsid-store-dag",
    "rsid-store-ext",
];

/// Daemon tools that live in their own crate but whose sources every daemon scan still
/// covers (#6744): `rsi-lander` holds the `rsi-rolling-land` binary, which was part of the
/// `rsid` package (and so of every scan over `crates/rsid/src`) before it moved. Not a
/// `DAEMON_SOURCE_PACKAGES` member: it is no `rsid*` crate and not store-family.
pub const DAEMON_TOOL_PACKAGES: &[&str] = &["rsi-lander"];

/// All daemon source roots (the daemon crates, then the daemon tools), relative to a supplied
/// workspace root.
pub fn daemon_source_roots(repo_root: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    DAEMON_SOURCE_PACKAGES
        .iter()
        .chain(DAEMON_TOOL_PACKAGES)
        .map(|package| repo_root.join("crates").join(package).join("src"))
}

/// The `rsi-e2e-seed` isolated-state fixture writer (local #122) is a test
/// tool: no daemon source may name its feature, binary or state marker. This
/// is the one rule: `rsid/tests/e2e_seed.rs` and the `seeder-references`
/// static guard (#6957) both call [`seeder_references`] and
/// [`seeder_rule_applies`].
pub const SEEDER_NEEDLES: &[&str] = &["e2e-seed", "e2e_seed", "rsi-e2e-isolated-state"];

/// Queue unit tests can name the integration-test target in a test filter.
/// This exact selector does not name a module, feature, executable or marker.
const SEEDER_TEST_SELECTOR: &str = "\"rsid=test:e2e_seed\"";

/// The seeder's own source (`crates/rsid/src/bin/rsi-e2e-seed.rs`), the one
/// daemon file that may name it.
pub const SEEDER_SOURCE_SUFFIX: &str = "src/bin/rsi-e2e-seed.rs";

/// One seeder reference: the 1-based line and the needle it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeederReference {
    pub line: usize,
    pub needle: &'static str,
}

/// Every seeder reference in `text`, one per (line, needle), in line order.
/// The exact queue selector `"rsid=test:e2e_seed"` is not a reference.
pub fn seeder_references(text: &str) -> Vec<SeederReference> {
    let mut found = Vec::new();
    for (at, line) in text.lines().enumerate() {
        let line = line.replace(SEEDER_TEST_SELECTOR, "\"\"");
        for needle in SEEDER_NEEDLES {
            if line.contains(needle) {
                found.push(SeederReference {
                    line: at + 1,
                    needle,
                });
            }
        }
    }
    found
}

/// Whether the rule judges `path` (under a daemon source root): every `.rs`
/// file except the seeder's own source.
pub fn seeder_rule_applies(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "rs") && !path.ends_with(SEEDER_SOURCE_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_seeder_rule_names_each_reference_by_line_and_skips_the_queue_selector() {
        let selector = r#"vec!["rsid=test:e2e_seed".to_owned()]"#;
        assert_eq!(seeder_references(selector), Vec::new());
        for needle in SEEDER_NEEDLES {
            let source = format!("{selector}\nfn run() {{ use_tool(\"{needle}\"); }}");
            assert_eq!(
                seeder_references(&source),
                vec![SeederReference { line: 2, needle }]
            );
        }
        // The selector beside a real reference on one line still counts it.
        assert_eq!(
            seeder_references("let f = \"rsid=test:e2e_seed\"; run(\"rsi-e2e-seed\");"),
            vec![SeederReference {
                line: 1,
                needle: "e2e-seed"
            }]
        );
    }

    #[test]
    fn the_seeder_rule_exempts_only_the_seeder_source() {
        assert!(seeder_rule_applies(Path::new("crates/rsid-ops/src/lib.rs")));
        assert!(seeder_rule_applies(Path::new(
            "crates/rsid/src/bin/rsid.rs"
        )));
        assert!(!seeder_rule_applies(Path::new(
            "crates/rsid/src/bin/rsi-e2e-seed.rs"
        )));
        assert!(!seeder_rule_applies(Path::new(
            "crates/rsid-ops/src/notes.md"
        )));
    }
}
