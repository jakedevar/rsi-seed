// #9764: Per-launch prompt and tool-list profiles, one default per provider,
// #9764: from the embedded `assets/session_profiles.json`.

use std::collections::HashSet;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::types::SessionProvider;

/// Flag passed to `seed-agent-mcp` alongside `--seed` when a profile selects
/// `ControlToolsMode::OnDemand`.
pub const ON_DEMAND_MCP_ARG: &str = "--on-demand";

/// Compact MCP dispatcher tool advertised in `--on-demand` mode alongside
/// `rsi_control_authority_catalog`.
pub const ON_DEMAND_CALL_TOOL: &str = "rsi_control_call";

/// Typed identifier of a session launch profile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionProfileId {
    #[default]
    Default,
    Lean,
}

impl SessionProfileId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Lean => "lean",
        }
    }
}

/// Built-in tools named by a profile's explicit tool list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum BuiltinTool {
    Bash,
    Read,
    Edit,
    Write,
}

impl BuiltinTool {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "Bash",
            Self::Read => "Read",
            Self::Edit => "Edit",
            Self::Write => "Write",
        }
    }
}

/// How Seed's own control tools (`seed-agent-mcp`) are exposed to the session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlToolsMode {
    #[default]
    Full,
    OnDemand,
}

/// What one profile changes. A field the data leaves out changes nothing.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionProfile {
    pub id: SessionProfileId,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub builtin_tools: Option<Vec<BuiltinTool>>,
    #[serde(default)]
    pub control_tools: ControlToolsMode,
    #[serde(default)]
    pub trim_optional_tools: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderProfiles {
    providers: Vec<SessionProvider>,
    default: SessionProfileId,
    profiles: Vec<SessionProfile>,
}

impl ProviderProfiles {
    fn get(&self, id: SessionProfileId) -> Option<&SessionProfile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }
}

static CATALOG: LazyLock<Vec<ProviderProfiles>> = LazyLock::new(|| {
    parse(include_str!("../assets/session_profiles.json"))
        .expect("embedded session_profiles.json must be valid")
});

/// Every provider stands in exactly one entry, so each lookup has an answer.
fn parse(src: &str) -> Result<Vec<ProviderProfiles>, String> {
    let catalog: Vec<ProviderProfiles> = serde_json::from_str(src).map_err(|e| e.to_string())?;
    let mut providers = HashSet::new();
    for entry in &catalog {
        let named = &entry.providers;
        if !named.iter().all(|provider| providers.insert(*provider)) {
            return Err(format!("a provider of {named:?} is listed twice"));
        }
        let mut ids = HashSet::new();
        if !entry.profiles.iter().all(|profile| ids.insert(profile.id)) {
            return Err(format!("{named:?} has a profile twice"));
        }
        if entry.get(entry.default).is_none() {
            return Err(format!("{named:?} lacks its default profile"));
        }
        for profile in &entry.profiles {
            let prompt = profile.prompt.as_deref();
            if prompt.is_some_and(|text| text.trim().is_empty() || text.contains('\0')) {
                return Err(format!("{named:?} has an unusable prompt"));
            }
            if let Some(tools) = &profile.builtin_tools
                && (tools.is_empty() || tools.iter().collect::<HashSet<_>>().len() != tools.len())
            {
                return Err(format!("{named:?} has an empty or repeated tool list"));
            }
        }
    }
    if providers.len() != SessionProvider::CANONICAL_NAMES.len() {
        return Err("a provider has no profiles".to_string());
    }
    Ok(catalog)
}

fn profiles_of(provider: SessionProvider) -> &'static ProviderProfiles {
    CATALOG
        .iter()
        .find(|entry| entry.providers.contains(&provider))
        .expect("the catalog names every provider")
}

/// Configured default profile for `provider`.
#[must_use]
pub fn default_profile_for(provider: SessionProvider) -> SessionProfileId {
    profiles_of(provider).default
}

/// The profile named `requested`, or the provider's default without a name.
///
/// # Errors
/// An unknown name is refused with the profiles this provider has.
pub fn resolve_profile(
    provider: SessionProvider,
    requested: Option<&str>,
) -> Result<SessionProfileId, String> {
    let entry = profiles_of(provider);
    let Some(name) = requested else {
        return Ok(entry.default);
    };
    let ids = || entry.profiles.iter().map(|profile| profile.id);
    ids().find(|id| id.as_str() == name).ok_or_else(|| {
        let known: Vec<_> = ids().map(SessionProfileId::as_str).collect();
        let known = known.join(", ");
        format!("unknown profile `{name}` for {provider:?}; known profiles: {known}")
    })
}

/// The profile data for an `id` that [`resolve_profile`] gave for `provider`.
#[must_use]
pub fn profile_spec(provider: SessionProvider, id: SessionProfileId) -> &'static SessionProfile {
    let entry = profiles_of(provider);
    entry
        .get(id)
        .or_else(|| entry.get(entry.default))
        .expect("the catalog holds each default")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_resolves_defaults_and_refuses_unknown_names() {
        for name in SessionProvider::CANONICAL_NAMES {
            let provider = SessionProvider::parse_name(name).expect("canonical name");
            for requested in [None, Some("default")] {
                let resolved = resolve_profile(provider, requested);
                assert_eq!(resolved, Ok(SessionProfileId::Default), "{provider:?}");
            }
            let spec = profile_spec(provider, SessionProfileId::Default);
            assert!(
                spec.prompt.is_none()
                    && spec.builtin_tools.is_none()
                    && spec.control_tools == ControlToolsMode::Full
                    && !spec.trim_optional_tools,
                "{spec:?}"
            );
        }
        for provider in [
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::Antigravity,
        ] {
            let lean = resolve_profile(provider, Some("lean"));
            assert_eq!(lean, Ok(SessionProfileId::Lean));
            let refused = resolve_profile(provider, Some("bogus")).unwrap_err();
            assert!(
                refused.contains("`bogus`") && refused.contains("known profiles: default, lean"),
                "{refused}"
            );
        }
        let refused = resolve_profile(SessionProvider::Harness, Some("lean")).unwrap_err();
        assert!(refused.ends_with("known profiles: default"), "{refused}");
    }

    #[test]
    fn a_catalog_that_leaves_a_lookup_unanswered_is_refused() {
        let named = SessionProvider::CANONICAL_NAMES;
        let entry = |providers: &[&str], default: &str, profiles: serde_json::Value| serde_json::json!({ "providers": providers, "default": default, "profiles": profiles });
        let plain = serde_json::json!([{ "id": "default" }]);
        let check = |catalog: &[serde_json::Value]| {
            parse(&serde_json::Value::from(catalog.to_vec()).to_string()).map(|_| ())
        };
        assert_eq!(check(&[entry(named, "default", plain.clone())]), Ok(()));
        for (why, catalog) in [
            (
                "no profiles",
                vec![entry(&named[1..], "default", plain.clone())],
            ),
            (
                "listed twice",
                vec![
                    entry(named, "default", plain.clone()),
                    entry(&named[..1], "default", plain.clone()),
                ],
            ),
            ("lacks its default", vec![entry(named, "lean", plain)]),
            (
                "tool list",
                vec![entry(
                    named,
                    "default",
                    serde_json::json!([{ "id": "default", "builtin_tools": [] }]),
                )],
            ),
        ] {
            let refused = check(&catalog).unwrap_err();
            assert!(refused.contains(why), "{why}: {refused}");
        }
    }
}
