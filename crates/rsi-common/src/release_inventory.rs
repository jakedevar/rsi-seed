//! #6744 step 1: which Cargo package builds each shipped binary, read from the
//! source tree being gated, built or deployed, never from a list compiled into
//! the running daemon or lander.
//!
//! Two sources, both from that tree:
//! - the release inventory `tools/release-members.tsv` (one feature-isolated
//!   Cargo invocation per line: the package, then the bins it ships). It is a
//!   curated list (which bins ship), so it stays a checked-in file that the
//!   release install, the deploy and the release guard all read; `cargo
//!   metadata` cannot say which bins ship.
//! - the tree's `cargo metadata`, which says which package owns a bin target.
//!   [`check_release_members`] holds the inventory to it before anything is
//!   built, and [`bin_package`] resolves a shipped bin's package for the gate.
//!
//! A tree whose inventory cannot be read, or whose manifests do not put a bin in
//! exactly one package, is refused with a typed code ([`RELEASE_INVENTORY_UNREADABLE`],
//! [`RELEASE_BIN_PACKAGE_UNRESOLVED`]). Nothing falls back to a compiled-in list.

use crate::agent_jobs::ReleaseBuildMember;
use crate::rolling_queue::WorkspaceMetadata;
use std::collections::BTreeSet;
use std::path::Path;

/// The release inventory, relative to a workspace root.
pub const RELEASE_INVENTORY_PATH: &str = "tools/release-members.tsv";

/// Typed refusal: the tree's release inventory is missing, unreadable or not
/// in canonical form.
pub const RELEASE_INVENTORY_UNREADABLE: &str = "release_inventory_unreadable";

/// Typed refusal: the tree's manifests do not put a shipped bin in exactly one
/// workspace package, or not in the package its inventory line names.
pub const RELEASE_BIN_PACKAGE_UNRESOLVED: &str = "release_bin_package_unresolved";

/// The shipped daemon binaries whose packages the gate also builds without the
/// test seam when a change reaches them (#1970). Binary names are stable
/// across the lander move; their packages are not, so they are resolved per tree.
pub const SHIPPED_DAEMON_BINS: &[&str] = &["rsid", "rsi-rolling-land"];

/// Render members in the inventory's canonical form: one line per member, the
/// package and its bins separated by tabs, each line ending in a newline. The
/// deploy stamp (`agent_deploy::release_build_stamp`) and the release guard read
/// these bytes, so a canonical file and its rendering are the same bytes.
#[must_use]
pub fn render_release_members(members: &[ReleaseBuildMember]) -> String {
    members
        .iter()
        .map(|member| {
            let mut line = member.package.clone();
            for bin in &member.bins {
                line.push('\t');
                line.push_str(bin);
            }
            line.push('\n');
            line
        })
        .collect()
}

/// Parse the inventory text. Refuses an empty inventory, a line without a bin,
/// a repeated package or bin, and any text that is not in canonical form (so
/// the stamp built from the parsed members equals the file's bytes).
pub fn parse_release_members(text: &str) -> Result<Vec<ReleaseBuildMember>, String> {
    let refuse = |detail: String| format!("{RELEASE_INVENTORY_UNREADABLE}: {detail}");
    let mut members = Vec::new();
    let (mut packages, mut bins) = (BTreeSet::new(), BTreeSet::new());
    for (index, line) in text.lines().enumerate() {
        let mut words = line.split('\t');
        let package = words.next().unwrap_or_default();
        let member_bins: Vec<String> = words.map(str::to_owned).collect();
        if package.is_empty() || member_bins.is_empty() {
            return Err(refuse(format!(
                "{RELEASE_INVENTORY_PATH} line {} needs a package and at least one bin",
                index + 1
            )));
        }
        if !packages.insert(package.to_owned()) {
            return Err(refuse(format!(
                "{RELEASE_INVENTORY_PATH} names package {package} twice"
            )));
        }
        for bin in &member_bins {
            if !bins.insert(bin.clone()) {
                return Err(refuse(format!(
                    "{RELEASE_INVENTORY_PATH} names bin {bin} twice"
                )));
            }
        }
        members.push(ReleaseBuildMember {
            package: package.to_owned(),
            bins: member_bins,
        });
    }
    if members.is_empty() {
        return Err(refuse(format!("{RELEASE_INVENTORY_PATH} is empty")));
    }
    if render_release_members(&members) != text {
        return Err(refuse(format!(
            "{RELEASE_INVENTORY_PATH} is not canonical (tab-separated words, one newline-terminated line per package)"
        )));
    }
    Ok(members)
}

/// The release inventory of the workspace at `root`.
pub fn release_members_at(root: &Path) -> Result<Vec<ReleaseBuildMember>, String> {
    let path = root.join(RELEASE_INVENTORY_PATH);
    let text = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "{RELEASE_INVENTORY_UNREADABLE}: cannot read {}: {error}",
            path.display()
        )
    })?;
    parse_release_members(&text)
}

/// The workspace packages of `metadata` with a bin target named `bin`.
fn bin_owners<'a>(metadata: &'a WorkspaceMetadata, bin: &str) -> Vec<&'a str> {
    let members: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    metadata
        .packages
        .iter()
        .filter(|package| members.contains(package.id.as_str()))
        .filter(|package| {
            package
                .targets
                .iter()
                .any(|target| target.name == bin && target.kind.iter().any(|kind| kind == "bin"))
        })
        .map(|package| package.name.as_str())
        .collect()
}

fn several_owners(bin: &str, owners: &[&str]) -> String {
    format!(
        "{RELEASE_BIN_PACKAGE_UNRESOLVED}: bin {bin} is a target of several packages: {}",
        owners.join(", ")
    )
}

/// The one workspace package of `metadata` with a bin target named `bin`.
pub fn bin_package<'a>(metadata: &'a WorkspaceMetadata, bin: &str) -> Result<&'a str, String> {
    match bin_owners(metadata, bin).as_slice() {
        [package] => Ok(package),
        [] => Err(format!(
            "{RELEASE_BIN_PACKAGE_UNRESOLVED}: no workspace package has a bin target named {bin}"
        )),
        owners => Err(several_owners(bin, owners)),
    }
}

/// The packages of `metadata` that build any of `bins`, deduplicated in bin
/// order. A bin no package builds is not shipped by that tree (the lander also
/// gates foreign workspaces); a bin several packages build is refused.
pub fn bin_packages(metadata: &WorkspaceMetadata, bins: &[&str]) -> Result<Vec<String>, String> {
    let mut packages = Vec::new();
    for bin in bins {
        match bin_owners(metadata, bin).as_slice() {
            [] => {}
            [package] => {
                if !packages.iter().any(|known| known == package) {
                    packages.push((*package).to_owned());
                }
            }
            owners => return Err(several_owners(bin, owners)),
        }
    }
    Ok(packages)
}

/// Refuse an inventory line whose bin the tree's manifests put in another
/// package (or in none): `cargo build -p <package> --bin <bin>` would fail.
pub fn check_release_members(
    metadata: &WorkspaceMetadata,
    members: &[ReleaseBuildMember],
) -> Result<(), String> {
    check_release_members_from(metadata, members, RELEASE_INVENTORY_PATH)
}

/// [`check_release_members`] for a member list that came from `origin` (the
/// inventory path, or the `params.release_members` of a submitted job, #1055):
/// the refusal names `origin`, the bin, the package it was listed under and the
/// package whose manifest owns it.
pub fn check_release_members_from(
    metadata: &WorkspaceMetadata,
    members: &[ReleaseBuildMember],
    origin: &str,
) -> Result<(), String> {
    for member in members {
        for bin in &member.bins {
            let owner = bin_package(metadata, bin)?;
            if owner != member.package {
                return Err(format!(
                    "{RELEASE_BIN_PACKAGE_UNRESOLVED}: {origin} builds bin {bin} from package {}, but the manifests put it in {owner}",
                    member.package
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(packages: &[(&str, &[&str])]) -> WorkspaceMetadata {
        serde_json::from_value(serde_json::json!({
            "workspace_members": packages.iter().map(|(name, _)| format!("{name}-id")).collect::<Vec<_>>(),
            "packages": packages.iter().map(|(name, bins)| serde_json::json!({
                "id": format!("{name}-id"), "name": name, "dependencies": [],
                "targets": std::iter::once(serde_json::json!({"name": name.replace('-', "_"), "kind": ["lib"]}))
                    .chain(bins.iter().map(|bin| serde_json::json!({"name": bin, "kind": ["bin"]})))
                    .collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    #[test]
    fn a_tree_that_moves_the_lander_resolves_it_to_its_new_package_6744() {
        let before = metadata(&[("rsid", &["rsid", "rsi-rolling-land"]), ("rsi", &["rsi"])]);
        let after = metadata(&[("rsid", &["rsid"]), ("rsi-lander", &["rsi-rolling-land"])]);
        assert_eq!(
            bin_packages(&before, SHIPPED_DAEMON_BINS).unwrap(),
            ["rsid"]
        );
        assert_eq!(
            bin_packages(&after, SHIPPED_DAEMON_BINS).unwrap(),
            ["rsid", "rsi-lander"]
        );
        let moved = parse_release_members("rsid\trsid\nrsi-lander\trsi-rolling-land\n").unwrap();
        assert_eq!(check_release_members(&after, &moved), Ok(()));
        let stale = parse_release_members("rsid\trsid\trsi-rolling-land\n").unwrap();
        let refusal = check_release_members(&after, &stale).unwrap_err();
        assert!(
            refusal.starts_with(RELEASE_BIN_PACKAGE_UNRESOLVED) && refusal.contains("rsi-lander"),
            "{refusal}"
        );
    }

    #[test]
    fn a_submitted_member_list_names_its_origin_and_the_owning_package_1055() {
        let after = metadata(&[("rsid", &["rsid"]), ("rsi-lander", &["rsi-rolling-land"])]);
        let stale = parse_release_members("rsid\trsid\trsi-rolling-land\n").unwrap();
        let refusal =
            check_release_members_from(&after, &stale, "params.release_members").unwrap_err();
        assert_eq!(
            refusal,
            format!(
                "{RELEASE_BIN_PACKAGE_UNRESOLVED}: params.release_members builds bin rsi-rolling-land from package rsid, but the manifests put it in rsi-lander"
            )
        );
        let moved = parse_release_members("rsid\trsid\nrsi-lander\trsi-rolling-land\n").unwrap();
        assert_eq!(
            check_release_members_from(&after, &moved, "params.release_members"),
            Ok(())
        );
    }

    #[test]
    fn an_unresolvable_bin_refuses_with_the_typed_code_6744() {
        let none = metadata(&[("rsid", &["rsid"])]);
        let twice = metadata(&[("rsid", &["rsid"]), ("other", &["rsid"])]);
        for refusal in [
            bin_package(&none, "rsi-rolling-land").unwrap_err(),
            bin_package(&twice, "rsid").unwrap_err(),
            bin_packages(&twice, SHIPPED_DAEMON_BINS).unwrap_err(),
        ] {
            assert!(
                refusal.starts_with(RELEASE_BIN_PACKAGE_UNRESOLVED),
                "{refusal}"
            );
        }
        // A foreign workspace ships no daemon bin: nothing to resolve, no refusal.
        let foreign = metadata(&[("forkcli", &["forkcli"])]);
        assert_eq!(bin_packages(&foreign, SHIPPED_DAEMON_BINS), Ok(Vec::new()));
    }

    #[test]
    fn an_unreadable_or_noncanonical_inventory_refuses_with_the_typed_code_6744() {
        let dir = tempfile::tempdir().unwrap();
        let missing = release_members_at(dir.path()).unwrap_err();
        assert!(
            missing.starts_with(RELEASE_INVENTORY_UNREADABLE),
            "{missing}"
        );
        for text in [
            "",
            "rsid\n",
            "rsid rsid\n",
            "rsid\trsid",
            "rsid\trsid\nrsid\trsi\n",
            "rsid\trsid\nrsi\trsid\n",
        ] {
            let refusal = parse_release_members(text).unwrap_err();
            assert!(
                refusal.starts_with(RELEASE_INVENTORY_UNREADABLE),
                "{text:?}: {refusal}"
            );
        }
        std::fs::create_dir(dir.path().join("tools")).unwrap();
        std::fs::write(
            dir.path().join(RELEASE_INVENTORY_PATH),
            "rsi\trsi\nrsid\trsid\trsi-rolling-land\n",
        )
        .unwrap();
        let members = release_members_at(dir.path()).unwrap();
        assert_eq!(members[1].bins, ["rsid", "rsi-rolling-land"]);
    }
}
