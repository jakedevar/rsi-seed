//! Fresh-install defaults for the helper Model Roles (#6598).
//!
//! Title, Prompt compiler, Memory (and the Session summarizer that follows
//! it) used to default to Local `gemma4:e4b`, so a host without Ollama failed
//! until someone picked a model. A role with no saved pick now defaults to the
//! cheapest Claude model the host's launch policy allows (the haiku class,
//! already the Title fallback). A saved pick is never touched. When the host
//! allows no Claude model the role is [`FreshRoleDefault::Unset`]: it shows
//! "unset: pick a model" and a call names that instead of failing silently
//! against an endpoint nobody set up.
//!
//! The daemon applies the default at boot and the TUI adopts the daemon's
//! resolved value; both resolve through [`resolve_fresh_role_default`] so they
//! cannot drift.

use crate::claude_catalog::CLAUDE_MODEL_CATALOG;
use crate::types::SessionProvider;

/// The Claude alias a fresh install uses when the launch policy admits it: the
/// same alias the Title fallback has always named.
pub const FRESH_ROLE_CLAUDE_ALIAS: &str = "haiku";

/// The row text of a role with no usable pick.
pub const ROLE_UNSET_LABEL: &str = "unset: pick a model";

/// The refusal a helper call returns for a role whose model is unset.
pub const ROLE_UNSET_REFUSAL: &str = "model_role_unset: no model is picked for this role; \
     pick one in Settings > Model Roles (the launch policy allows no Claude model, so there is no default)";

/// What a role with no saved pick resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreshRoleDefault {
    /// Run on this provider and model.
    Pick {
        provider: SessionProvider,
        model: String,
    },
    /// The host allows no Claude model: the operator must pick one.
    Unset,
}

impl FreshRoleDefault {
    /// The `(provider, model)` the role stores. `Unset` stores an empty model,
    /// which the helper routes refuse with [`ROLE_UNSET_REFUSAL`].
    #[must_use]
    pub fn stored(&self) -> (SessionProvider, String) {
        match self {
            Self::Pick { provider, model } => (*provider, model.clone()),
            Self::Unset => (SessionProvider::Local, String::new()),
        }
    }
}

/// Resolve the default for a role with no saved pick. `admits(provider, model)`
/// is the host's launch policy (allowlist and provider profile): the cheapest
/// Claude model it admits wins, haiku class first, then any catalogued Claude
/// model. No admitted Claude model gives [`FreshRoleDefault::Unset`].
#[must_use]
pub fn resolve_fresh_role_default(
    admits: &dyn Fn(SessionProvider, &str) -> bool,
) -> FreshRoleDefault {
    let haiku_class = std::iter::once(FRESH_ROLE_CLAUDE_ALIAS).chain(
        CLAUDE_MODEL_CATALOG
            .iter()
            .map(|spec| spec.id)
            .filter(|id| id.contains("haiku")),
    );
    // Cheapest first after the haiku class: the catalog lists newest and
    // largest first, so walk it from the end.
    let rest = CLAUDE_MODEL_CATALOG
        .iter()
        .rev()
        .map(|spec| spec.id)
        .filter(|id| !id.contains("haiku"));
    haiku_class
        .chain(rest)
        .find(|model| admits(SessionProvider::Claude, model))
        .map_or(FreshRoleDefault::Unset, |model| FreshRoleDefault::Pick {
            provider: SessionProvider::Claude,
            model: model.to_string(),
        })
}

/// Whether a stored role model is the unset marker.
#[must_use]
pub fn role_model_is_unset(model: &str) -> bool {
    model.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch_allowlist::launch_model_allowed;

    fn allowlist(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|e| (*e).to_string()).collect()
    }

    fn resolve_under(list: &[String]) -> FreshRoleDefault {
        resolve_fresh_role_default(&|provider, model| {
            launch_model_allowed(list, Some(provider), Some(model))
        })
    }

    #[test]
    fn an_unrestricted_host_defaults_to_the_haiku_alias() {
        assert_eq!(
            resolve_under(&[]),
            FreshRoleDefault::Pick {
                provider: SessionProvider::Claude,
                model: "haiku".to_string()
            }
        );
    }

    #[test]
    fn an_allowlist_naming_the_haiku_model_picks_that_id() {
        assert_eq!(
            resolve_under(&allowlist(&["gpt-6-sol", "claude-haiku-4-5-20251001"])),
            FreshRoleDefault::Pick {
                provider: SessionProvider::Claude,
                model: "claude-haiku-4-5-20251001".to_string()
            }
        );
    }

    #[test]
    fn an_allowlist_with_only_bigger_claude_models_picks_the_cheapest_allowed() {
        assert_eq!(
            resolve_under(&allowlist(&["claude-opus-5-5", "claude-sonnet-5"])),
            FreshRoleDefault::Pick {
                provider: SessionProvider::Claude,
                model: "claude-sonnet-5".to_string()
            }
        );
    }

    #[test]
    fn a_host_that_allows_no_claude_model_resolves_to_unset() {
        let default = resolve_under(&allowlist(&["gpt-6-sol", "z-ai/glm-5.3-flashx"]));
        assert_eq!(default, FreshRoleDefault::Unset);
        let (provider, model) = default.stored();
        assert_eq!(provider, SessionProvider::Local);
        assert!(role_model_is_unset(&model));
    }
}
