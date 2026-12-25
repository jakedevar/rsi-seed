//! #7510: cache hygiene, the profile's cache seam (`CachePreference::Hygiene`).
//!
//! A provider bills the front of a request it has seen at a fraction of the
//! price. The loop's own deliberate steps used to change that front: the wrap-up
//! and handoff-reminder steps narrowed the tool list or set `tool_choice`, and the
//! final-answer and length-stop retries lowered the effort. Under hygiene the loop
//! keeps the front where the route allows:
//!
//! * a route with native tools keeps the whole tool list and the tool choice on
//!   those steps; the loop refuses (never runs) a call the step does not allow;
//! * a retry keeps the configured effort when the effort is part of the cached
//!   prefix (Anthropic models, where a thinking change invalidates the cached
//!   messages); on every other route the effort is outside the cache key, so the
//!   retry still lowers it at no cache cost;
//! * each request carries a stable per-session key ([`session_key`]) that the
//!   Responses route sends as `prompt_cache_key` and OpenRouter as `session_id`.
//!
//! The base profile ([`CachePreference::Base`]) sends exactly what it sent before.

use crate::profile::CachePreference;
use crate::types::{ChatMessage, MessageRole, RequestCache};
use rsi_common::model_utils::{VendorFamily, vendor_family};
use rsi_common::types::SessionProvider;
use sha2::{Digest, Sha256};

/// Prefix of every key, so a provider log names its origin.
const KEY_PREFIX: &str = "rsi-";

/// What one session's loop does under its profile's cache seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheHygiene {
    on: bool,
}

impl CacheHygiene {
    #[must_use]
    pub fn of(preference: CachePreference) -> Self {
        Self {
            on: preference == CachePreference::Hygiene,
        }
    }

    /// Whether a deliberate step keeps the tool list and tool choice. Only a
    /// route with native tools is asked to; on any other the step is unchanged.
    #[must_use]
    pub fn keeps_tools(self, native_tools: bool) -> bool {
        self.on && native_tools
    }

    /// Whether a retry keeps the configured effort for `model`.
    #[must_use]
    pub fn retry_keeps_effort(self, model: &str) -> bool {
        self.on && effort_in_cached_prefix(model)
    }

    /// The cache hints of a loop request over `messages`.
    #[must_use]
    pub fn request_cache(self, model: &str, messages: &[ChatMessage]) -> RequestCache {
        RequestCache {
            session_key: self.on.then(|| session_key(model, messages)),
            one_off: false,
            one_off_tail: false,
        }
    }
}

/// Whether `model`'s effort is part of the cached prefix: on Anthropic models
/// the effort sets the thinking parameters, and a thinking change invalidates
/// the cached messages.
#[must_use]
pub fn effort_in_cached_prefix(model: &str) -> bool {
    vendor_family(SessionProvider::Harness, model) == Some(VendorFamily::Anthropic)
}

/// Whether an OpenRouter upstream for `model` caches only behind an explicit
/// marker. OpenRouter's caching guide: Anthropic takes the request-level
/// automatic `cache_control`; OpenAI, DeepSeek, Z.AI, Grok and Moonshot cache
/// automatically; Gemini 2.5 and later cache implicitly.
#[must_use]
pub fn upstream_needs_cache_marker(model: &str) -> bool {
    vendor_family(SessionProvider::Harness, model) == Some(VendorFamily::Anthropic)
}

/// A stable key for one session's requests: a digest of the model and the
/// leading system message, which stays fixed for the session (a resumed turn
/// puts the same composed prompt back at the front). Two sessions with the same
/// front share a key, which is what a cache-routing key is for. 36 bytes, within
/// every route's limit (OpenRouter takes 256).
#[must_use]
pub fn session_key(model: &str, messages: &[ChatMessage]) -> String {
    let system = messages
        .first()
        .filter(|message| message.role == MessageRole::System)
        .map_or("", |message| message.content.as_str());
    let mut digest = Sha256::new();
    digest.update(b"rsi-cache-key/v1\0");
    digest.update(model.as_bytes());
    digest.update(b"\0");
    digest.update(system.as_bytes());
    let hex = hex::encode(digest.finalize());
    format!("{KEY_PREFIX}{}", &hex[..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_profile_sets_no_hint_and_changes_no_step() {
        let base = CacheHygiene::of(CachePreference::Base);
        let messages = [ChatMessage::system("front"), ChatMessage::user("hi")];
        assert_eq!(base.request_cache("m", &messages), RequestCache::default());
        assert!(!base.keeps_tools(true));
        assert!(!base.retry_keeps_effort("claude-opus-5-5"));
    }

    #[test]
    fn hygiene_keys_the_session_front_and_keeps_steps_where_the_route_allows() {
        let on = CacheHygiene::of(CachePreference::Hygiene);
        let first = [ChatMessage::system("front"), ChatMessage::user("one")];
        let later = [
            ChatMessage::system("front"),
            ChatMessage::user("one"),
            ChatMessage::user("two"),
        ];
        let key = on.request_cache("gpt-5.6", &first).session_key.unwrap();
        assert!(key.starts_with("rsi-") && key.len() == 36, "{key}");
        // The key follows the front, not the growing conversation.
        assert_eq!(
            on.request_cache("gpt-5.6", &later).session_key,
            Some(key.clone())
        );
        let other = [ChatMessage::system("another front")];
        assert_ne!(
            on.request_cache("gpt-5.6", &other).session_key,
            Some(key.clone())
        );
        assert_ne!(on.request_cache("gpt-5.5", &first).session_key, Some(key));
        assert!(on.keeps_tools(true));
        assert!(!on.keeps_tools(false));
        assert!(on.retry_keeps_effort("claude-opus-5-5"));
        assert!(on.retry_keeps_effort("anthropic/claude-sonnet-5"));
        assert!(!on.retry_keeps_effort("gpt-5.6"));
        assert!(!on.retry_keeps_effort("deepseek/deepseek-v4"));
    }

    fn request(model: &str, cache: RequestCache) -> crate::types::ChatRequest {
        crate::types::ChatRequest {
            cache,
            tools: vec![crate::types::HarnessToolSpec {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters_json: r#"{"type":"object"}"#.into(),
                freeform: None,
                kind: crate::types::HarnessToolSpecKind::Function,
            }],
            ..crate::types::ChatRequest::one_off(
                model,
                vec![ChatMessage::system("front"), ChatMessage::user("go")],
                Some(64),
            )
        }
    }

    fn keyed() -> RequestCache {
        RequestCache {
            session_key: Some("rsi-0123".into()),
            ..RequestCache::default()
        }
    }

    fn chat_body(request: &crate::types::ChatRequest, openrouter: bool) -> serde_json::Value {
        crate::providers::openai_api::build_request_body(
            request,
            &crate::providers::openai_api::ChatCompletionsWire {
                merge_system_into_user: false,
                native_tools: true,
                max_tokens_field: "max_tokens",
                tool_choice_none: false,
                disable_streaming: false,
                openrouter_reasoning: openrouter,
                replay_reasoning: openrouter,
                reasoning_effort_wire: &|_| None,
            },
        )
    }

    /// Wire fixture: Responses sends the key as `prompt_cache_key`; a request
    /// without one sends no such field.
    #[test]
    fn responses_carries_the_key_as_prompt_cache_key() {
        use crate::providers::openai_responses::{PROMPT_CACHE_KEY, request_body};
        let body = request_body(&request("gpt-5.6", keyed()));
        assert_eq!(body[PROMPT_CACHE_KEY], "rsi-0123");
        let body = request_body(&request("gpt-5.6", RequestCache::default()));
        assert!(body.get(PROMPT_CACHE_KEY).is_none());
    }

    /// Wire fixture: OpenRouter sends the key as `session_id`, with the
    /// request-level marker only for an upstream that needs one; a direct Chat
    /// route and a request without a key send neither.
    #[test]
    fn openrouter_carries_the_session_id_and_a_marker_where_the_upstream_needs_it() {
        use crate::providers::openai_api::{OPENROUTER_CACHE_CONTROL, OPENROUTER_SESSION_ID};
        let claude = chat_body(&request("anthropic/claude-sonnet-5", keyed()), true);
        assert_eq!(claude[OPENROUTER_SESSION_ID], "rsi-0123");
        assert_eq!(
            claude[OPENROUTER_CACHE_CONTROL],
            serde_json::json!({"type": "ephemeral"})
        );
        let gpt = chat_body(&request("openai/gpt-5.6", keyed()), true);
        assert_eq!(gpt[OPENROUTER_SESSION_ID], "rsi-0123");
        assert!(gpt.get(OPENROUTER_CACHE_CONTROL).is_none());
        let direct = chat_body(&request("claude-sonnet-5", keyed()), false);
        assert!(direct.get(OPENROUTER_SESSION_ID).is_none());
        assert!(direct.get(OPENROUTER_CACHE_CONTROL).is_none());
        let unkeyed = chat_body(
            &request("anthropic/claude-sonnet-5", RequestCache::default()),
            true,
        );
        assert!(unkeyed.get(OPENROUTER_SESSION_ID).is_none());
        assert!(unkeyed.get(OPENROUTER_CACHE_CONTROL).is_none());
    }

    /// Wire fixture: a one-off side call places no Messages cache marker; a
    /// session request keeps its three (tools, system, latest user turn).
    #[test]
    fn a_one_off_call_places_no_messages_marker() {
        let markers = |body: &serde_json::Value| body.to_string().matches("cache_control").count();
        let one_off = RequestCache {
            one_off: true,
            ..RequestCache::default()
        };
        let body = crate::providers::anthropic::build_request_body(
            &request("claude-sonnet-5", one_off),
            false,
            false,
        );
        assert_eq!(markers(&body), 0);
        assert_eq!(body["system"][0]["text"], "front");
        let body = crate::providers::anthropic::build_request_body(
            &request("claude-sonnet-5", RequestCache::default()),
            false,
            false,
        );
        assert_eq!(markers(&body), 3);
        assert_eq!(
            body["system"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }
}
