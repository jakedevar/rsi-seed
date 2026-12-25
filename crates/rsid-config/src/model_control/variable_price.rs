//! Variable-price OpenRouter models (#7276): routers such as
//! `typesafe/jev-router` or `openrouter/auto` pick a model per request, and
//! OpenRouter's catalog lists their price as `"-1"` (the price of whichever
//! model the router picks). They have no list price, so [`price_for_model`]
//! knows none, and they are never given a guessed one.
//!
//! Two rules make them usable without treating them as free:
//!
//! * **Settlement.** A call's cost is the `usage.cost` OpenRouter reports for
//!   it, recorded verbatim (`cost::resolve_invocation_cost`), as for every
//!   OpenRouter model. Only when a call reports no cost is it estimated, and
//!   then at the ceiling below, never at zero.
//! * **Pre-call ceiling.** A router can only pick a model from OpenRouter's own
//!   catalog, so no call can cost more per token than the most expensive model
//!   in it. The ceiling is the highest prompt and the highest completion price
//!   among the priced models of the catalog fetches seen since the daemon
//!   started (each class taken separately, cache reads at the prompt ceiling).
//!   It only grows, so a narrower later fetch never lowers it. A per-call bound
//!   (the bench task cap) uses it through [`call_bound_price`].
//!
//! Both tables are filled by OpenRouter catalog discovery
//! (`rsid_ops::openrouter`), in memory, like the discovered prices. Before the
//! first fetch a router is not known to be variable-price and has no bound, so
//! a bound that needs one refuses it by its own typed code.

use super::cost::{ModelPrice, price_for_model};
use std::collections::HashSet;

#[derive(Default)]
struct VariablePriceTable {
    models: HashSet<String>,
    ceiling: Option<ModelPrice>,
}

static TABLE: parking_lot::RwLock<Option<VariablePriceTable>> = parking_lot::RwLock::new(None);

/// The ceiling of a set of catalog prices: the highest prompt and completion
/// price, each taken separately; cache reads and writes at the prompt
/// ceiling. `None` when no price is given or any rate is not a finite,
/// non-negative number.
#[must_use]
pub fn price_ceiling<'a>(prices: impl IntoIterator<Item = &'a ModelPrice>) -> Option<ModelPrice> {
    let mut input: Option<f64> = None;
    let mut output: Option<f64> = None;
    for price in prices {
        let rates = [
            Some(price.input_per_mtok),
            Some(price.output_per_mtok),
            price.cache_read_per_mtok,
            price.cache_write_per_mtok,
            price.cache_write_1h_per_mtok,
        ];
        if rates
            .iter()
            .flatten()
            .any(|rate| !rate.is_finite() || *rate < 0.0)
        {
            continue;
        }
        let prompt = [
            Some(price.input_per_mtok),
            price.cache_read_per_mtok,
            price.cache_write_per_mtok,
            price.cache_write_1h_per_mtok,
        ]
        .into_iter()
        .flatten()
        .fold(0.0_f64, f64::max);
        input = Some(input.map_or(prompt, |current| current.max(prompt)));
        output = Some(output.map_or(price.output_per_mtok, |current| {
            current.max(price.output_per_mtok)
        }));
    }
    Some(ModelPrice {
        input_per_mtok: input?,
        output_per_mtok: output?,
        cache_read_per_mtok: Some(input?),
        cache_write_per_mtok: Some(input?),
        cache_write_1h_per_mtok: Some(input?),
    })
}

fn max_price(a: ModelPrice, b: ModelPrice) -> ModelPrice {
    let max = |x: Option<f64>, y: Option<f64>| match (x, y) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, y) => x.or(y),
    };
    ModelPrice {
        input_per_mtok: a.input_per_mtok.max(b.input_per_mtok),
        output_per_mtok: a.output_per_mtok.max(b.output_per_mtok),
        cache_read_per_mtok: max(a.cache_read_per_mtok, b.cache_read_per_mtok),
        cache_write_per_mtok: max(a.cache_write_per_mtok, b.cache_write_per_mtok),
        cache_write_1h_per_mtok: max(a.cache_write_1h_per_mtok, b.cache_write_1h_per_mtok),
    }
}

/// Record one catalog fetch: the ids it lists with a variable (`"-1"`) price,
/// and the ceiling of its priced models ([`price_ceiling`]). Ids are added,
/// never removed, and the ceiling only grows.
pub fn publish_variable_price_catalog(
    models: impl IntoIterator<Item = String>,
    ceiling: Option<ModelPrice>,
) {
    let mut table = TABLE.write();
    let table = table.get_or_insert_with(VariablePriceTable::default);
    table.models.extend(models);
    if let Some(ceiling) = ceiling {
        table.ceiling = Some(match table.ceiling {
            Some(current) => max_price(current, ceiling),
            None => ceiling,
        });
    }
}

fn lookup<T>(model: &str, read: impl Fn(&VariablePriceTable, &str) -> Option<T>) -> Option<T> {
    let table = TABLE.read();
    let table = table.as_ref()?;
    let model = model.trim();
    read(table, model).or_else(|| {
        // An explicit `openrouter/` routing prefix in front of a vendor id
        // (`openrouter/typesafe/jev-router`); a router id that is itself
        // `openrouter/<name>` is found by the exact lookup above.
        let rest = model.strip_prefix("openrouter/")?;
        read(table, rest)
    })
}

/// Whether OpenRouter's catalog lists `model` with a variable (`"-1"`) price.
#[must_use]
pub fn is_variable_price_model(model: &str) -> bool {
    lookup(model, |table, id| table.models.contains(id).then_some(())).is_some()
}

/// The pre-call ceiling of a variable-price `model` (module docs), `None` for
/// any other model or before a catalog fetch has given a ceiling.
#[must_use]
pub fn variable_price_ceiling(model: &str) -> Option<ModelPrice> {
    lookup(model, |table, id| {
        table.models.contains(id).then_some(table.ceiling).flatten()
    })
}

/// The price a per-call upper bound uses: the model's own price
/// ([`price_for_model`]), else the ceiling of a variable-price model, else
/// `None` (no bound: the caller refuses by its own typed code).
#[must_use]
pub fn call_bound_price(model: &str) -> Option<ModelPrice> {
    price_for_model(model).or_else(|| variable_price_ceiling(model))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(input: f64, output: f64, read: Option<f64>, write: Option<f64>) -> ModelPrice {
        ModelPrice {
            input_per_mtok: input,
            output_per_mtok: output,
            cache_read_per_mtok: read,
            cache_write_per_mtok: write,
            cache_write_1h_per_mtok: write,
        }
    }

    #[test]
    fn the_ceiling_takes_each_class_from_the_most_expensive_model() {
        let ceiling = price_ceiling(&[
            price(0.5, 30.0, Some(0.05), None),
            price(15.0, 2.0, None, Some(18.75)),
            price(f64::NAN, 1_000.0, None, None),
        ])
        .unwrap();
        assert_eq!(ceiling.input_per_mtok, 18.75);
        assert_eq!(ceiling.output_per_mtok, 30.0);
        assert_eq!(ceiling.cache_read_per_mtok, Some(18.75));
        assert_eq!(ceiling.cache_write_per_mtok, Some(18.75));
        assert_eq!(price_ceiling(&[]), None);
    }

    #[test]
    fn a_router_is_bounded_by_the_ceiling_and_an_unknown_model_is_not() {
        let router = format!("test-7276/router-{}", uuid::Uuid::new_v4());
        let meta = format!("openrouter/test-7276-auto-{}", uuid::Uuid::new_v4());
        assert!(!is_variable_price_model(&router));
        assert_eq!(call_bound_price(&router), None);

        publish_variable_price_catalog(
            [router.clone(), meta.clone()],
            Some(price(40.0, 160.0, Some(40.0), Some(40.0))),
        );
        assert!(is_variable_price_model(&router));
        assert!(is_variable_price_model(&format!("openrouter/{router}")));
        assert!(is_variable_price_model(&meta));
        let bound = call_bound_price(&router).unwrap();
        // The ceiling only grows: another test's fetch may raise it, never lower it.
        assert!(bound.input_per_mtok >= 40.0 && bound.output_per_mtok >= 160.0);
        assert!(call_bound_price(&meta).unwrap().output_per_mtok >= 160.0);

        let unknown = format!("test-7276/other-{}", uuid::Uuid::new_v4());
        assert!(!is_variable_price_model(&unknown));
        assert_eq!(variable_price_ceiling(&unknown), None);
        assert_eq!(call_bound_price(&unknown), None);
    }

    /// A router call settles at the cost OpenRouter reported; with no reported
    /// cost it is estimated at the ceiling, never free; an unknown model stays
    /// unpriced (NULL).
    #[test]
    fn a_router_call_settles_at_its_reported_cost_and_is_never_free() {
        use crate::model_control::cost::ModelCallUsage;
        use crate::model_control::cost::resolve_invocation_cost;
        let router = format!("test-7276/settle-{}", uuid::Uuid::new_v4());
        let usage = |cost: Option<f64>| ModelCallUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            estimated_cost_usd: cost,
            ..ModelCallUsage::default()
        };
        assert_eq!(
            resolve_invocation_cost("Harness", Some(&router), &usage(None)),
            None,
            "before discovery the router is unpriced, not free"
        );
        publish_variable_price_catalog(
            [router.clone()],
            Some(price(2.0, 8.0, Some(2.0), Some(2.0))),
        );
        assert_eq!(
            resolve_invocation_cost("Harness", Some(&router), &usage(Some(0.0042))),
            Some(0.0042)
        );
        // 1M in + 1M out at no less than the $2 / $8 ceiling.
        let estimate = resolve_invocation_cost("Harness", Some(&router), &usage(None)).unwrap();
        assert!(estimate >= 10.0 - 1e-9, "{estimate}");
    }
}
