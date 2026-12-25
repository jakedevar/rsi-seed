//! Bounded provider-family classification for independent review admission.

use crate::types::SessionProvider;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewModelFamily {
    Anthropic,
    OpenAI,
    Google,
    ZAi,
    DeepSeek,
    Qwen,
    Meta,
    Mistral,
    MoonshotAi,
    MiniMax,
    Unknown,
}

impl ReviewModelFamily {
    /// The named families as review ledgers record them (`unknown` excluded).
    pub const NAMED: [&'static str; 10] = [
        "anthropic",
        "openai",
        "google",
        "zai",
        "deepseek",
        "qwen",
        "meta",
        "mistral",
        "moonshotai",
        "minimax",
    ];

    /// The family's ledger name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAI => "openai",
            Self::Google => "google",
            Self::ZAi => "zai",
            Self::DeepSeek => "deepseek",
            Self::Qwen => "qwen",
            Self::Meta => "meta",
            Self::Mistral => "mistral",
            Self::MoonshotAi => "moonshotai",
            Self::MiniMax => "minimax",
            Self::Unknown => "unknown",
        }
    }
}

/// #6284: one launch (a reviewer, or a session that contributed) as the review
/// independence rules see it: its family and its model identity
/// ([`crate::model_utils::review_model_identity`]), `None` when unnamed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewLaunchIdentity {
    pub family: ReviewModelFamily,
    pub model: Option<String>,
}

impl ReviewLaunchIdentity {
    pub fn of(provider: SessionProvider, model: Option<&str>) -> Self {
        Self {
            family: review_model_family(provider, model),
            model: model.and_then(crate::model_utils::review_model_identity),
        }
    }
}

/// The comma-joined session ids of a review refusal detail (empty for none).
pub fn joined_ids(ids: Option<&BTreeSet<Uuid>>) -> String {
    ids.into_iter()
        .flatten()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// #6284: the review `independence: model` rule, an explicit topology opt-in
/// (#6226). `contributors` maps each contributor's model identity (`unknown`
/// when it cannot be named) to its sessions. Only a reviewer whose model a
/// contributor ran is barred; an unknown family or model on either side still
/// fails closed. `Err` is the refusal code with its detail.
pub fn require_model_independence(
    contributors: &BTreeMap<String, BTreeSet<Uuid>>,
    reviewer: &ReviewLaunchIdentity,
) -> Result<(), String> {
    if reviewer.family == ReviewModelFamily::Unknown {
        return Err("manager_review_reviewer_family_unknown".to_owned());
    }
    let Some(model) = reviewer.model.as_deref() else {
        return Err("manager_review_reviewer_model_unknown".to_owned());
    };
    for barred in ["unknown", model] {
        if let Some(ids) = contributors.get(barred) {
            return Err(format!(
                "manager_review_model_conflict: model={barred} barred_by={}",
                joined_ids(Some(ids))
            ));
        }
    }
    Ok(())
}

/// #8623: whether two launches may run the same model, compared by [`crate::model_utils::review_model_identity`]; an id it cannot name (`opus`) is the same as any model of its family.
#[must_use]
pub fn same_review_model(a: &str, b: &str) -> bool {
    use crate::model_utils::review_model_identity;
    match (review_model_identity(a), review_model_identity(b)) {
        (Some(a), Some(b)) => a == b,
        _ => {
            review_model_family(SessionProvider::Local, Some(a))
                == review_model_family(SessionProvider::Local, Some(b))
        }
    }
}

// #8701: a routed id whose model slug names no family takes its vendor path segment's, from the table vendor_family reads.
fn routed_vendor_family(model: &str) -> Option<ReviewModelFamily> {
    use crate::model_utils::VendorFamily;
    let (vendor, _) = model.split_once('/')?;
    Some(match crate::model_utils::vendor_segment(vendor)? {
        VendorFamily::Anthropic => ReviewModelFamily::Anthropic,
        VendorFamily::OpenAi => ReviewModelFamily::OpenAI,
        VendorFamily::Google => ReviewModelFamily::Google,
        VendorFamily::DeepSeek => ReviewModelFamily::DeepSeek,
        VendorFamily::ZAi => ReviewModelFamily::ZAi,
        VendorFamily::MoonshotAi => ReviewModelFamily::MoonshotAi,
        VendorFamily::MiniMax => ReviewModelFamily::MiniMax,
        VendorFamily::ThinkingMachines => return None,
    })
}

const BEDROCK_REGION_PREFIXES: [&str; 8] =
    ["us", "eu", "apac", "global", "jp", "au", "ca", "us-gov"];

/// #8730: the family a Bedrock model or inference-profile id names through its vendor segment (`us.openai.gpt-oss-120b`, `anthropic.claude-sonnet-5-5-v1:0`), after an optional region prefix.
fn bedrock_vendor_family(name: &str) -> Option<ReviewModelFamily> {
    let mut rest = name;
    if let Some((region, tail)) = rest.split_once('.')
        && BEDROCK_REGION_PREFIXES.contains(&region)
    {
        rest = tail;
    }
    let (vendor, _) = rest.split_once('.')?;
    match vendor {
        "anthropic" => Some(ReviewModelFamily::Anthropic),
        "openai" => Some(ReviewModelFamily::OpenAI),
        "google" => Some(ReviewModelFamily::Google),
        "zai" => Some(ReviewModelFamily::ZAi),
        "deepseek" => Some(ReviewModelFamily::DeepSeek),
        "qwen" => Some(ReviewModelFamily::Qwen),
        "meta" => Some(ReviewModelFamily::Meta),
        "mistral" => Some(ReviewModelFamily::Mistral),
        _ => None,
    }
}

/// A recognized model identity wins over the transport provider. An unrecognized
/// nonempty model is unknown, even on a vendor-specific transport.
pub fn review_model_family(provider: SessionProvider, model: Option<&str>) -> ReviewModelFamily {
    let model = model.map(str::trim).filter(|model| !model.is_empty());
    if let Some(model) = model {
        let lower = model.to_ascii_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        if let Some(family) = bedrock_vendor_family(name) {
            return family;
        }
        if name.starts_with("claude-")
            || ["opus", "sonnet", "haiku", "fable"]
                .iter()
                .any(|family| name.starts_with(family))
        {
            return ReviewModelFamily::Anthropic;
        }
        if name.starts_with("gpt-")
            || name.starts_with("codex")
            || (name.starts_with('o') && name.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        {
            return ReviewModelFamily::OpenAI;
        }
        if name.starts_with("gemini-") || name.starts_with("gemma-") {
            return ReviewModelFamily::Google;
        }
        if name.starts_with("glm-") {
            return ReviewModelFamily::ZAi;
        }
        if name.starts_with("deepseek-") {
            return ReviewModelFamily::DeepSeek;
        }
        if name.starts_with("qwen") {
            return ReviewModelFamily::Qwen;
        }
        if name.starts_with("llama") {
            return ReviewModelFamily::Meta;
        }
        if ["mistral", "mixtral", "codestral", "ministral", "pixtral"]
            .iter()
            .any(|family| name.starts_with(family))
        {
            return ReviewModelFamily::Mistral;
        }
        if name.starts_with("kimi-") {
            return ReviewModelFamily::MoonshotAi;
        }
        if name.starts_with("minimax-") {
            return ReviewModelFamily::MiniMax;
        }
        return routed_vendor_family(&lower).unwrap_or(ReviewModelFamily::Unknown);
    }
    match provider {
        SessionProvider::Claude => ReviewModelFamily::Anthropic,
        SessionProvider::Codex | SessionProvider::CodexAppServer => ReviewModelFamily::OpenAI,
        SessionProvider::Antigravity => ReviewModelFamily::Google,
        _ => ReviewModelFamily::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_wins_over_transport_and_vendor_prefix_is_stripped() {
        assert_eq!(
            review_model_family(SessionProvider::Codex, Some("sonnet")),
            ReviewModelFamily::Anthropic
        );
        assert_eq!(
            review_model_family(SessionProvider::OpenRouter, Some("z-ai/glm-5.3-flashx")),
            ReviewModelFamily::ZAi
        );
        assert_eq!(
            review_model_family(SessionProvider::OpenRouter, Some("openai/gpt-6-sol")),
            ReviewModelFamily::OpenAI
        );
        assert_eq!(
            review_model_family(
                SessionProvider::Pioneer,
                Some("deepseek-ai/DeepSeek-V4-Flash")
            ),
            ReviewModelFamily::DeepSeek
        );
        assert_eq!(
            review_model_family(SessionProvider::Local, Some("mystery")),
            ReviewModelFamily::Unknown
        );
    }

    #[test]
    fn supported_families_and_missing_models_are_bounded() {
        for (model, expected) in [
            ("o3", ReviewModelFamily::OpenAI),
            ("gemini-3.5-pro-high", ReviewModelFamily::Google),
            ("qwen3-coder", ReviewModelFamily::Qwen),
            ("llama-4", ReviewModelFamily::Meta),
            ("mistral-large", ReviewModelFamily::Mistral),
        ] {
            assert_eq!(
                review_model_family(SessionProvider::Local, Some(model)),
                expected
            );
        }
        assert_eq!(
            review_model_family(SessionProvider::Claude, None),
            ReviewModelFamily::Anthropic
        );
        assert_eq!(
            review_model_family(SessionProvider::Pioneer, None),
            ReviewModelFamily::Unknown
        );
        assert_eq!(
            review_model_family(SessionProvider::Codex, Some("mystery")),
            ReviewModelFamily::Unknown
        );
    }

    #[test]
    fn a_routed_kimi_or_minimax_reviewer_is_a_named_ledger_family_8701() {
        for (model, expected) in [
            ("moonshotai/kimi-k3.1-pro", ReviewModelFamily::MoonshotAi),
            ("minimax/minimax-m3", ReviewModelFamily::MiniMax),
        ] {
            let family = review_model_family(SessionProvider::OpenRouter, Some(model));
            assert_eq!(family, expected, "{model}");
            assert!(ReviewModelFamily::NAMED.contains(&family.name()), "{model}");
        }
        assert_eq!(
            review_model_family(
                SessionProvider::OpenRouter,
                Some("thinkingmachines/tinker-1")
            ),
            ReviewModelFamily::Unknown
        );
    }

    #[test]
    fn a_routed_vendor_segment_names_the_family_when_the_slug_does_not_8701() {
        for (model, expected) in [
            ("moonshotai/moonshot-v2", ReviewModelFamily::MoonshotAi),
            ("minimax/abab-7", ReviewModelFamily::MiniMax),
            ("google/lyria-3", ReviewModelFamily::Google),
            ("z-ai/charglm-4", ReviewModelFamily::ZAi),
            ("deepseek/janus-pro", ReviewModelFamily::DeepSeek),
            ("google/gemini-4-carbon", ReviewModelFamily::Google),
            ("moonshotai/glm-5.3", ReviewModelFamily::ZAi),
            ("thinkingmachines/tinker-1", ReviewModelFamily::Unknown),
            ("nousresearch/hermes-5", ReviewModelFamily::Unknown),
        ] {
            assert_eq!(
                review_model_family(SessionProvider::OpenRouter, Some(model)),
                expected,
                "{model}"
            );
        }
    }

    #[test]
    fn the_family_follows_the_model_id_whatever_the_provider_route_8623() {
        use SessionProvider::{Antigravity, Bedrock, Claude, Codex, CodexAppServer, OpenRouter};
        for (provider, model, expected) in [
            (Claude, "claude-opus-5-5", ReviewModelFamily::Anthropic),
            (
                Bedrock,
                "anthropic/claude-sonnet-5-5",
                ReviewModelFamily::Anthropic,
            ),
            (
                OpenRouter,
                "anthropic/claude-opus-5-5",
                ReviewModelFamily::Anthropic,
            ),
            (Codex, "gpt-6.1-terra", ReviewModelFamily::OpenAI),
            (Codex, "gpt-6.3-astra", ReviewModelFamily::OpenAI),
            (CodexAppServer, "codex-mini", ReviewModelFamily::OpenAI),
            (OpenRouter, "openai/gpt-6-astra", ReviewModelFamily::OpenAI),
            (
                Antigravity,
                "gemini-3.5-pro-high",
                ReviewModelFamily::Google,
            ),
            (OpenRouter, "google/gemma-4-27b", ReviewModelFamily::Google),
            (
                OpenRouter,
                "deepseek/deepseek-v4",
                ReviewModelFamily::DeepSeek,
            ),
            (OpenRouter, "z-ai/glm-5", ReviewModelFamily::ZAi),
            (OpenRouter, "qwen/qwen3-coder", ReviewModelFamily::Qwen),
            (
                OpenRouter,
                "meta-llama/llama-4-maverick",
                ReviewModelFamily::Meta,
            ),
            (
                OpenRouter,
                "mistralai/codestral-2",
                ReviewModelFamily::Mistral,
            ),
            (OpenRouter, "x-ai/grok-5", ReviewModelFamily::Unknown),
        ] {
            assert_eq!(
                review_model_family(provider, Some(model)),
                expected,
                "{provider:?} {model}"
            );
        }
    }

    #[test]
    fn bedrock_prefixed_ids_name_their_vendor_family_8730() {
        use SessionProvider::Bedrock;
        for (model, expected) in [
            (
                "us.anthropic.claude-sonnet-5-5-v1:0",
                ReviewModelFamily::Anthropic,
            ),
            ("anthropic.claude-opus-5-5", ReviewModelFamily::Anthropic),
            ("global.openai.gpt-5.6-sol", ReviewModelFamily::OpenAI),
            ("us.openai.gpt-6-luna", ReviewModelFamily::OpenAI),
            ("openai.gpt-oss-120b-1:0", ReviewModelFamily::OpenAI),
            ("us.deepseek.r1-v1:0", ReviewModelFamily::DeepSeek),
            ("us.meta.llama4-maverick-v1:0", ReviewModelFamily::Meta),
            ("eu.mistral.mistral-large", ReviewModelFamily::Mistral),
            ("qwen.qwen3-coder-480b", ReviewModelFamily::Qwen),
            ("us.amazon.nova-pro-v1:0", ReviewModelFamily::Unknown),
            (
                "arn:aws:bedrock:us-east-1:111122223333:inference-profile/us.openai.gpt-6-luna",
                ReviewModelFamily::OpenAI,
            ),
        ] {
            assert_eq!(
                review_model_family(Bedrock, Some(model)),
                expected,
                "{model}"
            );
        }
    }

    #[test]
    fn bedrock_openai_author_admits_claude_and_bars_openai_8730() {
        let author = Uuid::from_u128(9);
        let source =
            ReviewLaunchIdentity::of(SessionProvider::Bedrock, Some("us.openai.gpt-6-luna"));
        let claude = ReviewLaunchIdentity::of(
            SessionProvider::Bedrock,
            Some("us.anthropic.claude-opus-5-5-v1:0"),
        );
        let openai = ReviewLaunchIdentity::of(SessionProvider::Codex, Some("gpt-6-astra"));
        assert_eq!(source.family, ReviewModelFamily::OpenAI);
        assert_eq!(claude.family, ReviewModelFamily::Anthropic);
        assert_eq!(openai.family, source.family);
        let contributors =
            BTreeMap::from([(source.model.clone().unwrap(), BTreeSet::from([author]))]);
        assert_eq!(require_model_independence(&contributors, &claude), Ok(()));
    }

    #[test]
    fn same_review_model_compares_the_canonical_identity_8623() {
        for (a, b) in [
            ("claude-opus-5-5", "claude-opus-5-5[1m]"),
            ("claude-opus-5-5", "Claude-Opus-5-5-20261001"),
            ("claude-opus-5-5", "anthropic/claude-opus-5-5"),
            ("gpt-6-astra", "GPT-6-Astra"),
            ("opus", "claude-opus-5-5"),
        ] {
            assert!(same_review_model(a, b), "{a} {b}");
        }
        for (a, b) in [
            ("claude-opus-5-5", "claude-sonnet-5-5"),
            ("claude-opus-5-5[1m]", "gpt-6.1-terra"),
            ("claude-sonnet-5-5", "gpt-6.3-astra"),
            ("gpt-6-astra", "gpt-6.1-terra"),
            ("opus", "gpt-6-astra"),
        ] {
            assert!(!same_review_model(a, b), "{a} {b}");
        }
    }

    #[test]
    fn family_names_cover_every_named_family_6284() {
        let named = [
            ReviewModelFamily::Anthropic,
            ReviewModelFamily::OpenAI,
            ReviewModelFamily::Google,
            ReviewModelFamily::ZAi,
            ReviewModelFamily::DeepSeek,
            ReviewModelFamily::Qwen,
            ReviewModelFamily::Meta,
            ReviewModelFamily::Mistral,
            ReviewModelFamily::MoonshotAi,
            ReviewModelFamily::MiniMax,
        ]
        .map(ReviewModelFamily::name);
        assert_eq!(named, ReviewModelFamily::NAMED);
        assert_eq!(ReviewModelFamily::Unknown.name(), "unknown");
    }

    #[test]
    fn model_rule_bars_only_a_contributor_model_6284() {
        let author = Uuid::from_u128(7);
        let contributors =
            BTreeMap::from([("claude-sonnet-5-5".to_owned(), BTreeSet::from([author]))]);
        let launch = |model: &str| ReviewLaunchIdentity::of(SessionProvider::Claude, Some(model));
        assert_eq!(
            require_model_independence(&contributors, &launch("claude-opus-5-5")),
            Ok(())
        );
        for same in ["claude-sonnet-5-5", "claude-sonnet-5-5-20261001"] {
            assert_eq!(
                require_model_independence(&contributors, &launch(same)),
                Err(format!(
                    "manager_review_model_conflict: model=claude-sonnet-5-5 barred_by={author}"
                ))
            );
        }
        assert_eq!(
            require_model_independence(&contributors, &launch("mystery")),
            Err("manager_review_reviewer_family_unknown".to_owned())
        );
        assert_eq!(
            require_model_independence(&contributors, &launch("opus")),
            Err("manager_review_reviewer_model_unknown".to_owned())
        );
        let unnamed = BTreeMap::from([("unknown".to_owned(), BTreeSet::from([author]))]);
        assert_eq!(
            require_model_independence(&unnamed, &launch("claude-opus-5-5")),
            Err(format!(
                "manager_review_model_conflict: model=unknown barred_by={author}"
            ))
        );
    }
}
