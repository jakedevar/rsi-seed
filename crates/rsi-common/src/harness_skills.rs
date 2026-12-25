//! #7511: the operator switch of Agent Skills in Harness sessions.
//!
//! `harness_skills_families` names the Harness profile families whose sessions
//! get the committed skills list in their system prompt: a comma-separated list
//! of family names (`base`, `anthropic`, `open_ai`, `deep_seek`, `z_ai`,
//! `google`) or `all`. Empty (the default) turns skills off everywhere, so a
//! profile is switched on only after its comparison. Read when a Harness session
//! launches. Operator-only: reachable through `GetDaemonConfig` /
//! `UpdateDaemonConfig` and the TUI settings page, never an agent verb.

/// The daemon config field.
pub const FIELD: &str = "harness_skills_families";

/// The value that switches skills on for every profile family.
pub const ALL: &str = "all";

/// The Harness profile family names the setting accepts, in the serde spelling
/// of `rsid_harness::profile::ProfileFamily`.
pub const FAMILIES: [&str; 6] = [
    "base",
    "anthropic",
    "open_ai",
    "deep_seek",
    "z_ai",
    "google",
];

/// Normalize the operator's text: names trimmed, lowercased, deduplicated and
/// kept in [`FAMILIES`] order, joined by commas; `all` alone stays `all`; a blank
/// value is `""` (off).
///
/// # Errors
/// A name that is not a family or `all`, or `all` mixed with family names.
pub fn normalize(raw: &str) -> Result<String, String> {
    let names: Vec<String> = raw
        .split([',', ' ', '\t', '\n'])
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect();
    if names.iter().any(|name| name == ALL) {
        if names.iter().all(|name| name == ALL) {
            return Ok(ALL.to_string());
        }
        return Err("`all` cannot be combined with family names".into());
    }
    if let Some(unknown) = names.iter().find(|name| !FAMILIES.contains(&name.as_str())) {
        return Err(format!(
            "unknown profile family `{unknown}`; expected `all` or a comma-separated list of {}",
            FAMILIES.join(", ")
        ));
    }
    Ok(FAMILIES
        .iter()
        .filter(|family| names.iter().any(|name| name == *family))
        .copied()
        .collect::<Vec<_>>()
        .join(","))
}

/// Whether the (normalized) setting switches skills on for `family`, a
/// [`FAMILIES`] name. An unreadable value is off.
#[must_use]
pub fn enabled_for(setting: &str, family: &str) -> bool {
    match normalize(setting) {
        Ok(value) if value == ALL => true,
        Ok(value) => value.split(',').any(|name| name == family),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_orders_dedupes_and_refuses_unknown_names() {
        assert_eq!(normalize("").unwrap(), "");
        assert_eq!(normalize("  ").unwrap(), "");
        assert_eq!(
            normalize("Google, anthropic ,anthropic").unwrap(),
            "anthropic,google"
        );
        assert_eq!(normalize("all").unwrap(), "all");
        assert_eq!(normalize("ALL, all").unwrap(), "all");
        assert!(normalize("all,anthropic").is_err());
        assert!(normalize("openai").unwrap_err().contains("open_ai"));
    }

    #[test]
    fn enabled_for_matches_only_named_families_and_all() {
        assert!(enabled_for("anthropic,deep_seek", "deep_seek"));
        assert!(!enabled_for("anthropic,deep_seek", "open_ai"));
        assert!(!enabled_for("", "anthropic"));
        assert!(enabled_for("all", "base"));
        assert!(!enabled_for("bogus", "base"));
    }
}
