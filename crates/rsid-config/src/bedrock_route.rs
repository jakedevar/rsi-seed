//! The Bedrock launch route that the runtime `config` resolves (#7189): the
//! default Bedrock model and the provider a Bedrock launch runs on. Moved out of
//! `rsid-store`'s `bedrock` with `config`; `rsid_store::bedrock` re-exports both
//! at their old paths.

use rsi_common::bedrock_model::{BedrockVendor, bedrock_vendor};
use rsi_common::types::SessionProvider;

pub const BEDROCK_DEFAULT_MODEL: &str = "global.openai.gpt-5.6-sol";

/// The runtime a new Bedrock launch runs on.
///
/// Bedrock is the operator-facing provider and the engine settings pick the
/// runtime (`api_route.bedrock`, the family engines `api_route.bedrock_claude`
/// and `_gpt`, and per-model overrides; `RuntimeConfig::bedrock_route_for`). GPT models stay on
/// [`SessionProvider::Bedrock`], whose spawn arm runs Codex or the Bedrock
/// Responses Harness. Claude models move to a concrete provider recorded on
/// the session, so a resume never switches engines:
///
/// * `claude_code` (legacy `codex_cli`) → [`SessionProvider::Claude`] (Claude
///   Code with `CLAUDE_CODE_USE_BEDROCK`), the native CLI for Claude.
/// * `harness` → [`SessionProvider::Harness`] (Bedrock `InvokeModel`).
#[must_use]
pub fn resolve_launch_provider(
    provider: SessionProvider,
    model: Option<&str>,
    route: crate::config::OpenRouterRoute,
) -> SessionProvider {
    if provider != SessionProvider::Bedrock
        || model.and_then(bedrock_vendor) != Some(BedrockVendor::Anthropic)
    {
        return provider;
    }
    match route {
        crate::config::OpenRouterRoute::Harness => SessionProvider::Harness,
        crate::config::OpenRouterRoute::CodexCli => SessionProvider::Claude,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_provider_follows_bedrock_route_and_vendor() {
        use crate::config::OpenRouterRoute::{CodexCli, Harness};
        let claude = Some("us.anthropic.claude-sonnet-5-v1:0");
        let gpt = Some("global.openai.gpt-5.6-sol");
        let bedrock = SessionProvider::Bedrock;
        assert_eq!(
            resolve_launch_provider(bedrock, claude, CodexCli),
            SessionProvider::Claude
        );
        assert_eq!(
            resolve_launch_provider(bedrock, claude, Harness),
            SessionProvider::Harness
        );
        // GPT keeps the Bedrock provider; its spawn arm applies the route.
        assert_eq!(resolve_launch_provider(bedrock, gpt, CodexCli), bedrock);
        assert_eq!(resolve_launch_provider(bedrock, gpt, Harness), bedrock);
        assert_eq!(
            resolve_launch_provider(bedrock, Some("us.meta.llama4-maverick-v1:0"), Harness),
            bedrock
        );
        assert_eq!(
            resolve_launch_provider(SessionProvider::Claude, claude, Harness),
            SessionProvider::Claude
        );
    }
}
