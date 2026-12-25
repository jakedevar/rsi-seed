//! The static model catalogs the pickers offer per provider (#4228 slice 4).
//! `rsi::app` re-exports them at their old paths.

use rsi_common::types::SessionProvider;

/// Available Claude models: (model_id, display_name).
///
/// This is the canonical catalog in `rsi_common::claude_catalog`, which the
/// daemon's `ClaudeClient::discover_models` also projects — the two lists had
/// drifted apart (the picker offered `claude-opus-4-5`, the daemon catalog did
/// not) and nothing pinned them together (V-002/F-124/F-158). Add or remove a
/// model there, once, and both surfaces move together; the catalog also
/// carries each model's context window, so the daemon can no longer advertise
/// "Fable 5 (1M)" here while computing fill against 128k.
///
/// Static fallback only. The daemon's `DiscoverModels` normally asks the
/// installed Claude CLI which models this account can use (its stream-json
/// `initialize` reply) and returns that list; this catalog is what the picker
/// shows when the daemon is unreachable or the probe fails.
pub const CLAUDE_MODELS: &[(&str, &str)] = rsi_common::claude_catalog::CLAUDE_MODEL_MENU;

/// Available Codex models: (model_id, display_name).
///
/// Static fallback only. The daemon normally asks the installed Codex CLI for
/// its bundled model catalog with `codex debug models --bundled`.
pub const CODEX_MODELS: &[(&str, &str)] = &[
    ("gpt-6-sol", "GPT-6-Sol"),
    ("gpt-6-luna", "GPT-6-Luna"),
    ("gpt-6-astra", "GPT-6-Astra"),
    ("gpt-5.5", "GPT-5.5"),
    ("gpt-5.2", "GPT-5.2"),
];

/// Minimal offline fallback for Pioneer. Explicit discovery always refreshes
/// the live account catalog; no vendor model list is baked into the TUI.
pub const PIONEER_MODELS: &[(&str, &str)] = &[("claude-sonnet-5", "Claude Sonnet 5")];

/// Minimal offline fallback for Bedrock. Explicit discovery replaces it with
/// all active GPT Responses inference profiles in the configured AWS region.
pub const BEDROCK_MODELS: &[(&str, &str)] =
    &[("global.openai.gpt-5.6-sol", "GPT-5.6 Sol (Global)")];

pub const OPENROUTER_MODELS: &[(&str, &str)] = &[("openai/gpt-5.2", "OpenAI GPT-5.2")];

/// Available local models: (model_id, display_name).
/// Defaults shown here; daemon also discovers models via GET /v1/models.
/// Ordered by throughput measured on this box (RTX 5080 16GB, dictate-agent
/// resident, ollama 0.32.7, `think:false`, 150-tok budget) — NOT by parameter
/// count:
///   e4b                     157.2 tok/s  <-- utility tier
///   12b     (multimodal)     84.5 tok/s  <-- text+vision+audio, 7.6GB
///   35b-a3b (MoE, 3B active) 58.9 tok/s  <-- strongest coding model that is fast
///   27b     (dense)           9.8 tok/s  <-- 17GB spills 16GB VRAM, CPU-bound
///
/// Two counter-intuitive results worth preserving:
///  1. The 35B MoE beats the smaller 27B dense by ~6x, because only 3B params
///     are active per token while the dense 27B does not fit in VRAM.
///  2. These numbers are ollama-version-sensitive: on ollama 0.20.5 the same
///     MoE measured 20.4 tok/s (2.9x slower). Re-measure after ollama upgrades
///     rather than trusting the figures above.
pub const LOCAL_MODELS: &[(&str, &str)] = &[
    ("qwen3.6:35b-a3b", "Qwen3.6 35B-A3B (MoE)"),
    ("gemma4:12b", "Gemma 4 12B (multimodal)"),
    ("gemma4:e4b", "Gemma 4 E4B (fast)"),
    ("qwen3.6:27b", "Qwen3.6 27B (slow: spills VRAM)"),
];

/// Available Antigravity models: (model_id, display_name).
///
/// Antigravity is a Gemini-only provider — do not add Claude/Anthropic model
/// IDs here even if the upstream `agy` CLI exposes them.
pub const ANTIGRAVITY_MODELS: &[(&str, &str)] = &[
    // The Gemini ids `agy models` listed on 2026-11-21 (agy 1.5.13, #7478); the
    // daemon's live catalog (`AgyClient::discover_models`) supersedes this list.
    ("gemini-3.8-flash-low", "Gemini 3.8 Flash (Low)"),
    ("gemini-3.8-flash-medium", "Gemini 3.8 Flash (Medium)"),
    ("gemini-3.8-flash-high", "Gemini 3.8 Flash (High)"),
    ("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
    ("gemini-4-neon-medium", "Gemini 4 Neon (Medium)"),
    ("gemini-4-neon-high", "Gemini 4 Neon (High)"),
    ("gemini-4-neon-xhigh", "Gemini 4 Neon (XHigh)"),
    ("gemini-4-argon-low", "Gemini 4 Argon (Low)"),
    ("gemini-4-argon-medium", "Gemini 4 Argon (Medium)"),
    ("gemini-4-argon-high", "Gemini 4 Argon (High)"),
    ("gemini-4-hydrogen-low", "Gemini 4 Hydrogen (Low)"),
    ("gemini-4-hydrogen-medium", "Gemini 4 Hydrogen (Medium)"),
    ("gemini-4-hydrogen-high", "Gemini 4 Hydrogen (High)"),
    ("gemini-4-hydrogen-xhigh", "Gemini 4 Hydrogen (XHigh)"),
    ("gpt-oss-120b-medium", "GPT OSS 120B Medium"),
];

/// The built-in providers a launch form's Provider field cycles, in order
/// (the new-session modal and the manager appointment form, #4352; the model
/// dropdown's own Tab cycle is `widget::model_dropdown`).
pub const PICKER_PROVIDERS: &[SessionProvider] = &[
    SessionProvider::Claude,
    SessionProvider::Codex,
    SessionProvider::Pioneer,
    SessionProvider::OpenRouter,
    SessionProvider::Bedrock,
    SessionProvider::Local,
    SessionProvider::Antigravity,
    SessionProvider::Harness,
];

/// [`PICKER_PROVIDERS`] the provider profile offers (#1407).
#[must_use]
pub fn offered_providers() -> Vec<SessionProvider> {
    PICKER_PROVIDERS
        .iter()
        .copied()
        .filter(|provider| crate::provider_profile_view::provider_offered(*provider))
        .collect()
}

/// The effort level after (or before) `current` on `ladder`: `None` (the
/// model's default) past either end or on an empty ladder, the first (or
/// last) level from `None`. The launch forms' Effort cycle.
#[must_use]
pub fn next_effort(current: Option<&str>, ladder: &[String], forward: bool) -> Option<String> {
    let Some(current) = current else {
        let edge = if forward {
            ladder.first()
        } else {
            ladder.last()
        };
        return edge.cloned();
    };
    let index = ladder.iter().position(|level| level == current)?;
    let next = if forward {
        index.checked_add(1)
    } else {
        index.checked_sub(1)
    };
    next.and_then(|next| ladder.get(next)).cloned()
}

pub fn models_for_provider(provider: SessionProvider) -> Vec<(String, String)> {
    // #1407: under the `aws_only` provider profile the pickers offer only
    // Bedrock Claude models, on the providers that run them as Claude Code.
    if crate::provider_profile_view::current()
        == rsi_common::provider_profile::ProviderProfile::AwsOnly
    {
        if !crate::provider_profile_view::provider_offered(provider) {
            return Vec::new();
        }
        return rsi_common::provider_profile::AWS_ONLY_MODELS
            .iter()
            .map(|(id, name)| ((*id).to_string(), (*name).to_string()))
            .collect();
    }
    let src = match provider {
        SessionProvider::Claude => CLAUDE_MODELS,
        SessionProvider::Codex | SessionProvider::CodexAppServer => CODEX_MODELS,
        SessionProvider::Pioneer => PIONEER_MODELS,
        SessionProvider::OpenRouter => OPENROUTER_MODELS,
        SessionProvider::Bedrock => BEDROCK_MODELS,
        SessionProvider::Local => LOCAL_MODELS,
        SessionProvider::Antigravity => ANTIGRAVITY_MODELS,
        SessionProvider::Harness => {
            // Harness models are dynamic (depend on API keys), return empty static list.
            // Real discovery uses DiscoverModels RPC which calls harness_models().
            return Vec::new();
        }
        _ => return Vec::new(),
    };
    src.iter()
        .map(|(id, name)| (id.to_string(), name.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_and_antigravity_providers_list_their_static_catalogs() {
        assert_eq!(
            models_for_provider(SessionProvider::Local).len(),
            LOCAL_MODELS.len()
        );
        assert_eq!(
            models_for_provider(SessionProvider::Antigravity).len(),
            ANTIGRAVITY_MODELS.len()
        );
        assert!(models_for_provider(SessionProvider::Harness).is_empty());
    }
}
