use std::collections::HashMap;

use rsi_common::provider_billing;
use rsi_common::types::{Session, SessionProvider};
use rsid_store::model_control::{ModelPrice, price_for_model};
use serde_json::Value;

use crate::claude::StreamEvent;
use crate::config::RuntimeConfig;
use crate::error::Result;
use crate::monitor::{TokenUsage, extract_token_usage};
use crate::store::Store;

pub const COST_BOUND_STOP_REASON: &str = "cost_bound:subscription_session";
pub const METERED_COST_BOUND_STOP_REASON: &str = "cost_bound:metered_session";

// #8872: above every recorded session's lifetime list-price spend, so only a runaway run reaches it.
const DEFAULT_BOUND_USD: f64 = 200.0;

// #8872: a model with no documented price still counts, so the bound never silently disappears.
const UNPRICED_MODEL: ModelPrice = ModelPrice {
    input_per_mtok: 5.0,
    output_per_mtok: 25.0,
    cache_read_per_mtok: Some(0.5),
    cache_write_per_mtok: Some(6.25),
    cache_write_1h_per_mtok: Some(10.0),
};

#[derive(Debug, Default, Clone, Copy)]
struct Tokens {
    prompt_with_cache: u64,
    cache_read: u64,
    cache_creation: u64,
    cache_creation_1h: u64,
    output: u64,
}

impl Tokens {
    fn zip(self, other: Self, field: fn(u64, u64) -> u64) -> Self {
        Self {
            prompt_with_cache: field(self.prompt_with_cache, other.prompt_with_cache),
            cache_read: field(self.cache_read, other.cache_read),
            cache_creation: field(self.cache_creation, other.cache_creation),
            cache_creation_1h: field(self.cache_creation_1h, other.cache_creation_1h),
            output: field(self.output, other.output),
        }
    }

    fn call(usage: &TokenUsage) -> Self {
        Self {
            prompt_with_cache: if usage.prompt_tokens_total > 0 {
                usage.prompt_tokens_total
            } else {
                usage.total_input
            },
            cache_read: usage.cache_read,
            cache_creation: usage.cache_creation,
            cache_creation_1h: usage.cache_creation_1h,
            output: usage.output,
        }
    }

    fn codex(usage: Option<&Value>) -> Self {
        let field = |name: &str| {
            usage
                .and_then(|usage| usage.get(name))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        Self {
            prompt_with_cache: field("input_tokens"),
            cache_read: field("cached_input_tokens"),
            output: field("output_tokens"),
            ..Self::default()
        }
    }

    fn list_price_usd(self, price: ModelPrice) -> f64 {
        let uncached = self
            .prompt_with_cache
            .saturating_sub(self.cache_read.saturating_add(self.cache_creation));
        let one_hour = self.cache_creation_1h.min(self.cache_creation);
        let five_minute = self.cache_creation - one_hour;
        let input = price.input_per_mtok;
        let write = price.cache_write_per_mtok.unwrap_or(input);
        (uncached as f64 * input
            + self.output as f64 * price.output_per_mtok
            + self.cache_read as f64 * price.cache_read_per_mtok.unwrap_or(input)
            + five_minute as f64 * write
            + one_hour as f64 * price.cache_write_1h_per_mtok.unwrap_or(write))
            / 1_000_000.0
    }
}

#[derive(Debug, Default)]
pub struct RunSpend {
    calls: Tokens,
    messages: HashMap<String, Tokens>,
    token_counts: Tokens,
    thread_base: Option<Tokens>,
}

impl RunSpend {
    pub fn observe(&mut self, event: &StreamEvent) {
        if event.event_type == "codex_token_count" {
            self.observe_token_count(&event.data);
        } else if let Some(usage) = extract_token_usage(event)
            // #8872: a thread-lifetime total would charge earlier runs to this one.
            && !usage.prompt_tokens_cumulative
        {
            self.observe_call(&usage);
        }
    }

    // #3534: one Claude message repeats its usage on each content block; count only its growth.
    fn observe_call(&mut self, usage: &TokenUsage) {
        let mut added = Tokens::call(usage);
        if let Some(id) = &usage.message_id {
            let counted = self.messages.entry(id.clone()).or_default();
            let now = added.zip(*counted, u64::max);
            added = now.zip(*counted, u64::saturating_sub);
            *counted = now;
        }
        self.calls = self.calls.zip(added, u64::saturating_add);
    }

    // #8872: Codex CLI may skip token counts, so its run spend is the thread total's growth.
    fn observe_token_count(&mut self, data: &Value) {
        let info = data.get("info");
        if let Some(total) = info.and_then(|info| info.get("total_token_usage")) {
            let total = Tokens::codex(Some(total));
            let last = Tokens::codex(info.and_then(|info| info.get("last_token_usage")));
            let first = total.zip(last, u64::saturating_sub);
            let base = *self.thread_base.get_or_insert(first);
            self.token_counts = total.zip(base, u64::saturating_sub);
        } else if let Some(usage) = data.get("turn_usage") {
            // #8872: the app server splits the prompt into uncached input and cache reads.
            let mut call = Tokens::codex(Some(usage));
            call.cache_read = usage
                .get("cache_read_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            call.prompt_with_cache = call.prompt_with_cache.saturating_add(call.cache_read);
            self.token_counts = self.token_counts.zip(call, u64::saturating_add);
        }
    }

    // #8872: one call can arrive in both shapes, so the larger total counts, never their sum.
    fn usd(&self, model: Option<&str>) -> f64 {
        let price = model.and_then(price_for_model).unwrap_or(UNPRICED_MODEL);
        self.calls
            .list_price_usd(price)
            .max(self.token_counts.list_price_usd(price))
    }

    pub async fn passed_bound(
        &self,
        session: &Session,
        runtime: &RuntimeConfig,
        store: &rsid_core::store_lock::Mutex<Store>,
    ) -> Option<&'static str> {
        let bound = runtime
            .subscription_session_cost_bound_usd()
            .unwrap_or(DEFAULT_BOUND_USD);
        let model = session.model.as_deref();
        let spent = self.usd(model);
        if spent < bound {
            return None;
        }
        let billed = is_subscription(&*store.lock().await, session.provider, model, runtime);
        match billed {
            Ok(subscription) => {
                // #8873: a metered run is a real bill, so it stops at the same bound.
                let reason = if subscription {
                    COST_BOUND_STOP_REASON
                } else {
                    METERED_COST_BOUND_STOP_REASON
                };
                tracing::warn!(
                    session_id = %session.id,
                    spent_usd = spent,
                    bound_usd = bound,
                    reason,
                    "Session reached its cost bound; stopping it"
                );
                Some(reason)
            }
            Err(error) => {
                tracing::warn!(session_id = %session.id, %error, "Cost bound billing check failed");
                None
            }
        }
    }
}

fn is_subscription(
    store: &Store,
    provider: SessionProvider,
    model: Option<&str>,
    runtime: &RuntimeConfig,
) -> Result<bool> {
    let name = format!("{provider:?}").to_ascii_lowercase();
    let login_name = if name == "codexappserver" {
        "codex"
    } else {
        &name
    };
    let login = store.get_daemon_setting(&format!("billing_login.{login_name}"))?;
    let configured = runtime
        .provider_billing_modes
        .read()
        .get(&format!("{name}_billing_mode"))
        .cloned();
    let mode = provider_billing::resolve(&name, model, configured.as_deref(), login.as_deref());
    Ok(!mode.is_metered())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::json;

    fn event(event_type: &str, data: Value) -> StreamEvent {
        StreamEvent {
            event_type: event_type.into(),
            data,
        }
    }

    fn claude_block(output: u64) -> StreamEvent {
        event(
            "assistant",
            json!({"message": {"id": "msg_a", "usage": {"input_tokens": 100_000,
                "cache_read_input_tokens": 200_000, "output_tokens": output}}}),
        )
    }

    fn token_count(total: [u64; 3], last: [u64; 3]) -> StreamEvent {
        let usage = |[input, cached, output]: [u64; 3]| {
            json!({"input_tokens": input, "cached_input_tokens": cached,
                "output_tokens": output})
        };
        event(
            "codex_token_count",
            json!({"info": {"total_token_usage": usage(total), "last_token_usage": usage(last)}}),
        )
    }

    fn assert_usd(spend: &RunSpend, usd: f64) {
        let got = spend.usd(Some("gpt-6.1-sol"));
        assert!((got - usd).abs() < 1e-9, "{got} != {usd}");
    }

    #[test]
    fn a_run_is_charged_only_what_it_added_at_list_price() {
        let mut claude = RunSpend::default();
        claude.observe(&claude_block(10_000));
        assert_usd(&claude, 0.32);
        claude.observe(&claude_block(60_000));
        assert_usd(&claude, 0.82);
        claude.observe(&event(
            "result",
            json!({"subtype": "turn_completed", "usage": {"input_tokens": 5_000_000,
                "output_tokens": 1_000_000, "prompt_tokens_total": 5_000_000,
                "prompt_tokens_cumulative": true}}),
        ));
        assert_usd(&claude, 0.82);

        let mut resumed_cli = RunSpend::default();
        resumed_cli.observe(&token_count(
            [5_000_000, 4_000_000, 1_000_000],
            [100_000, 0, 10_000],
        ));
        assert_usd(&resumed_cli, 0.30);
        resumed_cli.observe(&token_count(
            [5_300_000, 4_200_000, 1_050_000],
            [200_000, 200_000, 40_000],
        ));
        assert_usd(&resumed_cli, 1.02);

        let mut app_server = RunSpend::default();
        let call = event(
            "codex_token_count",
            json!({"turn_usage": {"input_tokens": 100_000, "cache_read_tokens": 200_000,
                "output_tokens": 60_000}}),
        );
        app_server.observe(&call);
        app_server.observe(&call);
        assert_usd(&app_server, 1.64);
        app_server.observe(&claude_block(60_000));
        assert_usd(&app_server, 1.64);
    }

    #[test]
    fn only_a_subscription_billed_session_falls_under_the_bound() {
        let store = Store::open_in_memory().expect("store");
        let runtime = RuntimeConfig::from_config(&Config::default());
        let billed = |provider| {
            is_subscription(&store, provider, Some("claude-opus-5"), &runtime).expect("billing")
        };
        assert!(billed(SessionProvider::Claude));
        assert!(!billed(SessionProvider::Harness));

        store
            .set_daemon_setting("billing_login.claude", "api_key")
            .expect("detected login");
        assert!(!billed(SessionProvider::Claude));

        runtime
            .update_field("claude_billing_mode", &json!("subscription"))
            .expect("operator override");
        assert!(billed(SessionProvider::Claude));
        runtime
            .update_field("codex_billing_mode", &json!("metered_api"))
            .expect("operator override");
        assert!(!billed(SessionProvider::Codex));
    }
}
