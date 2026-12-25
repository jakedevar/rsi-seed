//! Reads rooted at the working directory.
//!
//! The terminal reads its working directory in four places: the slash-command
//! discovery at start, the `@` file walk of a prompt, the command-file model
//! check at submit and the git remote probe of `report-issue`. A terminal
//! started inside the old harness's property would read that property through
//! them. Each site asks [`readable`] first and reads nothing when it says no.

use rsi_common::identity::old_harness::Property;
use std::path::Path;

/// Whether `path` may be read as a scan root: it is not, does not lie inside
/// and does not hold property of the old harness.
#[must_use]
pub fn readable(path: &Path) -> bool {
    readable_beside(path, rsi_common::identity::old_harness_property())
}

/// [`readable`] against an explicit `property`, so a test can plant one.
#[must_use]
pub fn readable_beside(path: &Path, property: &Property) -> bool {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    property.overlaps(&absolute).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn planted() -> (PathBuf, Property) {
        let home = PathBuf::from("/nonexistent-user-home/u");
        let property = Property::for_user_homes(std::slice::from_ref(&home));
        (home, property)
    }

    #[test]
    fn a_root_inside_the_old_property_is_not_readable() {
        let (home, property) = planted();
        for inside in [
            home.join(".rsi/sandboxes/aaaa"),
            home.join(".rsi"),
            home.join("rsi"),
        ] {
            assert!(!readable_beside(&inside, &property), "{inside:?}");
        }
    }

    #[test]
    fn a_root_outside_the_old_property_is_readable() {
        let (home, property) = planted();
        for outside in [
            home.join("work/project"),
            home.join(".rsi-seed"),
            "/tmp".into(),
        ] {
            assert!(readable_beside(&outside, &property), "{outside:?}");
        }
    }
}
