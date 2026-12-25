//! Harness model discovery: the models a Harness launch can use, given the
//! credentials the key vault can resolve.
//!
//! #6285: the menu is each backend's own model-list API, read from the
//! [`super::live_models`] cache; no backend keeps a hardcoded list, because
//! every backend the Harness lists has a list API (the module docs name each
//! API and its documentation). A backend whose list is not fetched yet, or
//! whose fetch failed, shows its last good list or nothing, degraded; it never
//! shows an invented one.

use super::live_models::{self, Backend, CatalogSource, HarnessCatalog};

/// The Harness menu now, from the cache: never waits for the network.
#[must_use]
pub fn harness_models() -> Vec<(String, String)> {
    harness_catalog().menu()
}

/// The Harness catalog with its per-backend provenance (live, stale or
/// unavailable, fetch time, degraded reason). Never waits for the network;
/// a missing or old list starts one background fetch.
#[must_use]
pub fn harness_catalog() -> HarnessCatalog {
    live_models::global().snapshot(&crate::vault::global(), crate::offline::is_offline())
}

/// Start the background fetch of every backend whose key resolves (daemon
/// start), so the first menu read finds a list.
pub fn warm_harness_model_catalog() {
    let _ = harness_catalog();
}

/// Whether a Harness launch of `model` is admitted by the model menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessModelVerdict {
    Admit,
    /// Not on the list that decides it; `candidates` are the ids to suggest
    /// the nearest match from.
    Unknown {
        candidates: Vec<String>,
    },
}

/// Judge `model` against the menu. A model of a listed backend is refused
/// only by that backend's fresh live list (a stale, unavailable or offline
/// list never refuses it). A model of no listed backend keeps the menu check
/// it always had: it is admitted only when it is on the menu, or when the
/// menu is empty.
#[must_use]
pub fn harness_model_verdict(model: &str) -> HarnessModelVerdict {
    verdict_in(&harness_catalog(), model)
}

pub(super) fn verdict_in(catalog: &HarnessCatalog, model: &str) -> HarnessModelVerdict {
    let model = model.trim();
    if let Some(backend) = Backend::for_model(model) {
        let Some(view) = catalog.view(backend) else {
            return HarnessModelVerdict::Admit;
        };
        if view.source != CatalogSource::Live
            || view.models.iter().any(|m| m.id.eq_ignore_ascii_case(model))
        {
            return HarnessModelVerdict::Admit;
        }
        return HarnessModelVerdict::Unknown {
            candidates: view.models.iter().map(|m| m.id.clone()).collect(),
        };
    }
    let menu = catalog.menu();
    if menu.is_empty() || menu.iter().any(|(id, _)| id.eq_ignore_ascii_case(model)) {
        HarnessModelVerdict::Admit
    } else {
        HarnessModelVerdict::Unknown {
            candidates: menu.into_iter().map(|(id, _)| id).collect(),
        }
    }
}

/// #6862: the efforts a Harness launch of `model` accepts, in ladder order:
/// what its resolved route carries, never a Claude or Codex CLI ladder. The
/// Anthropic adapter takes an adaptive-thinking model's effort verbatim, so
/// it offers the model's own ladder; a thinking-budget model distinguishes
/// only `low|medium|high`. Every other route offers the levels its wire hands
/// over unchanged (`harness_route_effort_levels`), and a route that sends no
/// effort (`gpt-4o`, `deepseek-reasoner`) offers none.
#[must_use]
pub fn harness_route_effort_ladder(model: &str) -> Vec<String> {
    const LMH: [&str; 3] = ["low", "medium", "high"];
    let claude = rsi_common::bedrock_model::anthropic_model_name(model).unwrap_or(model);
    let levels: &[&str] = if claude.starts_with("claude-") {
        let ladder = rsi_common::model_utils::effort_ladder(claude);
        if rsi_common::launch_choice::uses_adaptive_thinking(claude) && !ladder.is_empty() {
            ladder
        } else {
            &LMH
        }
    } else {
        rsid_store::store_support::compatible_table::harness_route_effort_levels(model)
    };
    levels.iter().map(|level| (*level).to_string()).collect()
}

/// #6862: the effort ladder of every model in the Harness `menu`, as the
/// `DiscoverModels` capabilities the launch form reads. An empty ladder states
/// that the model's route takes no effort.
#[must_use]
pub fn harness_effort_capabilities(
    menu: &[(String, String)],
) -> Vec<rsi_common::model_utils::ModelEffortCapabilities> {
    menu.iter()
        .map(
            |(model, _)| rsi_common::model_utils::ModelEffortCapabilities {
                model: model.clone(),
                supported_efforts: harness_route_effort_ladder(model),
                default_effort: None,
            },
        )
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::harness_api::live_models::{BackendView, ListedModel};
    use std::sync::Arc;

    fn view(backend: Backend, source: CatalogSource, ids: &[&str]) -> BackendView {
        BackendView {
            backend,
            source,
            fetched_at: None,
            degraded_reason: (source != CatalogSource::Live).then_some("list_timeout"),
            models: Arc::new(
                ids.iter()
                    .map(|id| ListedModel {
                        id: (*id).to_string(),
                        label: format!("{id} (Direct)"),
                        context_window: None,
                    })
                    .collect(),
            ),
        }
    }

    /// #6285: only a fresh live list refuses a model of its own backend.
    #[test]
    fn a_backend_model_is_refused_only_by_its_fresh_live_list() {
        let live = HarnessCatalog {
            backends: vec![view(
                Backend::Inception,
                CatalogSource::Live,
                &["mercury-2", "mercury-3"],
            )],
        };
        assert_eq!(verdict_in(&live, "mercury-3"), HarnessModelVerdict::Admit);
        assert_eq!(
            verdict_in(&live, "mercury-9"),
            HarnessModelVerdict::Unknown {
                candidates: vec!["mercury-2".into(), "mercury-3".into()]
            }
        );
        let stale = HarnessCatalog {
            backends: vec![view(
                Backend::Inception,
                CatalogSource::Stale,
                &["mercury-2"],
            )],
        };
        assert_eq!(verdict_in(&stale, "mercury-3"), HarnessModelVerdict::Admit);
        // A pending Anthropic list admits a Claude model; the live Inception
        // list does not decide it.
        let mixed = HarnessCatalog {
            backends: vec![
                view(Backend::Inception, CatalogSource::Live, &["mercury-3"]),
                view(Backend::Anthropic, CatalogSource::Unavailable, &[]),
            ],
        };
        assert_eq!(
            verdict_in(&mixed, "claude-sonnet-5"),
            HarnessModelVerdict::Admit
        );
    }

    /// A model of no listed backend keeps the menu check.
    #[test]
    fn an_unlisted_route_model_is_judged_against_the_whole_menu() {
        let catalog = HarnessCatalog {
            backends: vec![view(
                Backend::Inception,
                CatalogSource::Live,
                &["mercury-3"],
            )],
        };
        assert_eq!(
            verdict_in(&catalog, "deepseek-chat"),
            HarnessModelVerdict::Unknown {
                candidates: vec!["mercury-3".into()]
            }
        );
        assert_eq!(
            verdict_in(&HarnessCatalog::default(), "deepseek-chat"),
            HarnessModelVerdict::Admit
        );
    }

    #[test]
    fn a_harness_model_ladder_is_the_ladder_of_its_route_6862() {
        let ladder = |model: &str| harness_route_effort_ladder(model);
        assert_eq!(
            ladder("claude-opus-5-5"),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            ladder("claude-3-7-sonnet-20250219"),
            ["low", "medium", "high"]
        );
        assert_eq!(
            ladder("gpt-5.6-sol"),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(ladder("o3-mini"), ["low", "medium", "high"]);
        assert_eq!(ladder("mercury-2"), ["low", "medium", "high"]);
        // The local Ollama route sends no effort either.
        for model in [
            "gpt-4o",
            "gpt-oss-120b",
            "deepseek-reasoner",
            "ollama/qwen3",
        ] {
            assert!(ladder(model).is_empty(), "{model}");
        }

        let menu = vec![
            ("gpt-5.6-sol".to_string(), "GPT".to_string()),
            ("gpt-4o".to_string(), "4o".to_string()),
        ];
        let capabilities = harness_effort_capabilities(&menu);
        assert_eq!(capabilities.len(), 2);
        assert_eq!(capabilities[0].model, "gpt-5.6-sol");
        assert_eq!(
            capabilities[0].supported_efforts,
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(capabilities[1].model, "gpt-4o");
        assert!(capabilities[1].supported_efforts.is_empty());
    }
}
