//! Provider identity and default-model rules shared by daemon launch preflights.
use rsi_common::types::SessionProvider;

pub fn provider_uses_launch_system_prompt(provider: SessionProvider) -> bool {
    matches!(
        provider,
        SessionProvider::Claude
            | SessionProvider::Local
            | SessionProvider::Antigravity
            | SessionProvider::Harness
            | SessionProvider::CodexAppServer
    )
}

pub fn launch_provider_label(provider: SessionProvider) -> String {
    format!("{provider:?}")
}

/// Issue #692: the model a provider will actually run for a stored or requested
/// `model`, i.e. with the provider's own default applied when none is named.
pub fn provider_effective_model(provider: SessionProvider, model: Option<&str>) -> Option<String> {
    let mut effective = model.map(str::to_string);
    apply_provider_model_default(provider, &mut effective);
    effective
}

pub fn apply_provider_model_default(provider: SessionProvider, model: &mut Option<String>) {
    if provider == SessionProvider::Pioneer {
        *model = Some(
            rsid_store::store_support::provider_defaults::pioneer_launch_model(model.as_deref())
                .to_string(),
        );
    } else if provider == SessionProvider::Bedrock && model.is_none() {
        *model = Some(rsid_store::bedrock::BEDROCK_DEFAULT_MODEL.to_string());
    } else if provider == SessionProvider::OpenRouter && model.is_none() {
        *model = Some(
            rsid_store::store_support::provider_defaults::OPENROUTER_DEFAULT_MODEL.to_string(),
        );
    }
}

/// The `ModelTier` a launch of `provider`/`model` will be classified as by
/// `admit_invocation`.
///
/// This co-locates the label pairing with the admission request that defines
/// it: `ModelAdmissionRequest` below sets BOTH `provider` and `backend` to
/// `launch_provider_label(provider)` (see the `admission_request` literal in
/// `launch_session_with_retry_admission`), and `admit_invocation`
/// (`model_control/mod.rs:602-606`) feeds exactly that pair plus the model
/// string into `classify_model_tier`. Any pre-check that wants to predict the
/// admission verdict MUST classify through this function — if the pairing
/// above ever changes, change it here in the same edit.
pub fn admission_model_tier(
    provider: SessionProvider,
    model: Option<&str>,
) -> rsi_common::model_control::ModelTier {
    rsid_store::model_control::admission_model_tier(provider, model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pioneer_launch_default_migrates_retired_router_and_preserves_explicit_model() {
        let mut model = None;
        apply_provider_model_default(SessionProvider::Pioneer, &mut model);
        assert_eq!(
            model.as_deref(),
            Some(rsid_store::store_support::provider_defaults::PIONEER_DEFAULT_MODEL)
        );

        let mut retired = Some(
            rsid_store::store_support::provider_defaults::PIONEER_RETIRED_AUTO_MODEL.to_string(),
        );
        apply_provider_model_default(SessionProvider::Pioneer, &mut retired);
        assert_eq!(
            retired.as_deref(),
            Some(rsid_store::store_support::provider_defaults::PIONEER_DEFAULT_MODEL)
        );

        let mut explicit = Some("pioneer/custom".to_string());
        apply_provider_model_default(SessionProvider::Pioneer, &mut explicit);
        assert_eq!(explicit.as_deref(), Some("pioneer/custom"));

        let mut codex = None;
        apply_provider_model_default(SessionProvider::Codex, &mut codex);
        assert!(codex.is_none());
    }

    #[test]
    fn admission_pairs_the_launch_label_and_routed_premium_ids_rank_premium_8701() {
        use rsi_common::model_control::ModelTier::{Local, Premium, Standard};
        for name in SessionProvider::CANONICAL_NAMES {
            let provider = SessionProvider::parse_name(name).unwrap();
            let label = launch_provider_label(provider);
            for model in [
                "google/gemini-4-carbon",
                "z-ai/glm-5.3",
                "qwen3",
                "gpt-6-sol",
            ] {
                assert_eq!(
                    admission_model_tier(provider, Some(model)),
                    rsid_store::model_control::classify_model_tier(
                        Some(&label),
                        Some(&label),
                        Some(model)
                    ),
                    "{name} {model}"
                );
            }
        }
        let openrouter = |model| admission_model_tier(SessionProvider::OpenRouter, Some(model));
        assert_eq!(openrouter("google/gemini-4-carbon"), Premium);
        assert_eq!(openrouter("anthropic/claude-opus-5-5"), Premium);
        assert_eq!(openrouter("deepseek/deepseek-v4.1-flash"), Standard);
        assert_eq!(openrouter("z-ai/glm-5.3"), Standard);
        assert_eq!(
            admission_model_tier(SessionProvider::Local, Some("gpt-6-sol")),
            Local
        );
    }
}
