//! Amazon Bedrock model-ID grammar shared by the daemon and the TUI.
//!
//! Bedrock addresses a model as `[<geo>.]<vendor>.<name>[-v<N>[:<M>]]`, e.g.
//! `global.openai.gpt-5.6-sol`, `us.anthropic.claude-sonnet-5-v1:0` or the
//! bare foundation-model form `anthropic.claude-haiku-4-5-20251001-v1:0`.

/// Which vendor API family a Bedrock model speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BedrockVendor {
    /// OpenAI GPT models (Responses / Chat Completions under `/openai/v1`).
    OpenAi,
    /// Anthropic Claude models (Messages format through `InvokeModel`).
    Anthropic,
}

/// The `<vendor>.<name>` remainder after an optional geography prefix.
fn vendor_and_name(model: &str) -> Option<(&str, &str)> {
    let model = model.trim();
    let (first, rest) = model.split_once('.')?;
    if first == "openai" || first == "anthropic" {
        return Some((first, rest));
    }
    // A geography prefix is a short lowercase word (`us`, `eu`, `apac`, `global`).
    if first.is_empty() || !first.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return None;
    }
    rest.split_once('.')
}

/// The vendor family of a Bedrock model ID, or `None` for anything that is not
/// a Bedrock OpenAI GPT or Anthropic Claude model ID.
///
/// GPT OSS is excluded: its Responses support lives on `bedrock-mantle`, not
/// the `bedrock-runtime` endpoints RSI uses.
#[must_use]
pub fn bedrock_vendor(model: &str) -> Option<BedrockVendor> {
    match vendor_and_name(model)? {
        ("openai", name) if name.starts_with("gpt-") && !name.starts_with("gpt-oss") => {
            Some(BedrockVendor::OpenAi)
        }
        ("anthropic", name) if name.starts_with("claude-") => Some(BedrockVendor::Anthropic),
        _ => None,
    }
}

/// The Anthropic model name inside a Bedrock Claude ID, without the Bedrock
/// `-v<N>[:<M>]` revision: `us.anthropic.claude-opus-5-5-v1:0` →
/// `claude-opus-5-5`. Dated IDs keep their date so they still match the
/// catalog (`claude-haiku-4-5-20251001`).
#[must_use]
pub fn anthropic_model_name(model: &str) -> Option<&str> {
    if bedrock_vendor(model) != Some(BedrockVendor::Anthropic) {
        return None;
    }
    let (_, name) = vendor_and_name(model)?;
    let name = name.split_once(':').map_or(name, |(base, _)| base);
    let name = match name.rsplit_once("-v") {
        Some((base, revision))
            if !revision.is_empty() && revision.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            base
        }
        _ => name,
    };
    Some(name)
}

/// Where a Harness-runtime session sends a model call (#5939), before any
/// model-name route further down (`claude-`, `gpt-`, the compatible table).
///
/// The one classification that both Harness dispatch
/// (`harness_api::provider::resolve_provider`) and resource accounting
/// ([`resource_provider_for_route`]) read, so the bucket a call is counted in
/// cannot drift from the host it actually reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessDispatch<'a> {
    /// An explicit endpoint: it takes precedence over every model-based route.
    ExplicitEndpoint(&'a str),
    /// AWS Bedrock, for either vendor family (Claude through `InvokeModel`,
    /// GPT through the Bedrock Responses endpoint).
    Bedrock(BedrockVendor),
    /// A non-Bedrock route chosen by the model name.
    ModelName,
}

impl HarnessDispatch<'_> {
    /// The endpoint a Harness call actually dispatches to, if any (#6984): an
    /// empty string is an unset endpoint. Every caller that classifies, gates
    /// or freezes a Harness route reads the endpoint through this one
    /// normalization, so none can disagree with dispatch about `Some("")`.
    #[must_use]
    pub fn explicit_endpoint(base_url: Option<&str>) -> Option<&str> {
        base_url.filter(|url| !url.is_empty())
    }

    /// Classify a Harness call of `model` with the configured `base_url`.
    #[must_use]
    pub fn resolve<'a>(model: &str, base_url: Option<&'a str>) -> HarnessDispatch<'a> {
        if let Some(url) = Self::explicit_endpoint(base_url) {
            return HarnessDispatch::ExplicitEndpoint(url);
        }
        bedrock_vendor(model).map_or(HarnessDispatch::ModelName, HarnessDispatch::Bedrock)
    }
}

/// Resource policies count the Bedrock billing provider for every call RSI
/// dispatches to Bedrock: Claude Code running an Anthropic Bedrock model, and
/// Harness running any Bedrock model (Claude or GPT) without an explicit
/// endpoint. Other identities stay exact.
#[must_use]
pub fn resource_provider(
    provider: crate::types::SessionProvider,
    model: Option<&str>,
) -> crate::types::SessionProvider {
    resource_provider_for_route(provider, model, None)
}

/// Resolve the billing bucket after endpoint overrides have been applied. A
/// Harness route follows [`HarnessDispatch`], so an explicit endpoint keeps
/// precedence over a model-based Bedrock route.
#[must_use]
pub fn resource_provider_for_route(
    provider: crate::types::SessionProvider,
    model: Option<&str>,
    base_url: Option<&str>,
) -> crate::types::SessionProvider {
    use crate::types::SessionProvider;
    let bedrock = match provider {
        SessionProvider::Claude => model.and_then(anthropic_model_name).is_some(),
        SessionProvider::Harness => model.is_some_and(|model| {
            matches!(
                HarnessDispatch::resolve(model, base_url),
                HarnessDispatch::Bedrock(_)
            )
        }),
        _ => false,
    };
    if bedrock {
        SessionProvider::Bedrock
    } else {
        provider
    }
}

/// The global Bedrock engine setting (#4909): `codex_cli` (each family on its
/// native CLI) or `harness`.
pub const BEDROCK_ROUTE_FIELD: &str = "api_route.bedrock";
/// The Bedrock Claude engine (#4909): `claude_code`, `harness` or `inherit`.
pub const BEDROCK_CLAUDE_ENGINE_FIELD: &str = "api_route.bedrock_claude";
/// The Bedrock GPT engine (#4909): `codex`, `harness` or `inherit`.
pub const BEDROCK_GPT_ENGINE_FIELD: &str = "api_route.bedrock_gpt";
/// The value of a family engine field that defers to [`BEDROCK_ROUTE_FIELD`].
pub const BEDROCK_ENGINE_INHERIT: &str = "inherit";
/// The stable code that opens every engine/model refusal.
pub const BEDROCK_ENGINE_MISMATCH_CODE: &str = "bedrock_engine_model_mismatch";

/// The model family that decides which Bedrock engines can run a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BedrockFamily {
    /// Anthropic Claude (`[<geo>.]anthropic.claude-*`).
    Claude,
    /// Every other Bedrock model: GPT and the OpenAI-compatible rest.
    Gpt,
}

impl BedrockFamily {
    /// The family of a Bedrock model ID (an optional `bedrock/` prefix is ignored).
    #[must_use]
    pub fn of(model: &str) -> Self {
        let model = model.strip_prefix("bedrock/").unwrap_or(model);
        if bedrock_vendor(model) == Some(BedrockVendor::Anthropic) {
            Self::Claude
        } else {
            Self::Gpt
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Gpt => "gpt",
        }
    }

    /// The family's native CLI engine, what the legacy `codex_cli` means.
    #[must_use]
    pub const fn native_engine(self) -> BedrockEngine {
        match self {
            Self::Claude => BedrockEngine::ClaudeCode,
            Self::Gpt => BedrockEngine::Codex,
        }
    }

    /// The engines that can run this family, native CLI first.
    #[must_use]
    pub const fn valid_engines(self) -> [BedrockEngine; 2] {
        [self.native_engine(), BedrockEngine::Harness]
    }

    /// The family engine field (`api_route.bedrock_claude` / `_gpt`).
    #[must_use]
    pub const fn engine_field(self) -> &'static str {
        match self {
            Self::Claude => BEDROCK_CLAUDE_ENGINE_FIELD,
            Self::Gpt => BEDROCK_GPT_ENGINE_FIELD,
        }
    }
}

/// The runtime a Bedrock session runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BedrockEngine {
    /// The Codex CLI against Bedrock's OpenAI-compatible endpoint (GPT only).
    Codex,
    /// Claude Code with `CLAUDE_CODE_USE_BEDROCK` (Claude only).
    ClaudeCode,
    /// RSI's Harness (both families).
    Harness,
}

impl BedrockEngine {
    pub const ALL: [Self; 3] = [Self::Codex, Self::ClaudeCode, Self::Harness];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude_code",
            Self::Harness => "harness",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|engine| engine.as_str() == value)
    }

    /// Whether this engine can run a model of `family`.
    #[must_use]
    pub const fn accepts(self, family: BedrockFamily) -> bool {
        matches!(
            (self, family),
            (Self::Harness, _)
                | (Self::Codex, BedrockFamily::Gpt)
                | (Self::ClaudeCode, BedrockFamily::Claude)
        )
    }

    /// `self` for a `family` model, or the typed refusal naming the valid engines.
    ///
    /// # Errors
    /// [`BedrockEngineMismatch`] when this engine cannot run the family.
    pub const fn for_family(self, family: BedrockFamily) -> Result<Self, BedrockEngineMismatch> {
        if self.accepts(family) {
            Ok(self)
        } else {
            Err(BedrockEngineMismatch {
                engine: self,
                family,
            })
        }
    }
}

/// A stored Bedrock engine choice: an explicit engine, or the legacy
/// `codex_cli` that means each family's native CLI (codex for GPT,
/// claude_code for Claude). Keeping the legacy spelling as its own value lets
/// an old row read back unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BedrockEngineSetting {
    /// Legacy `codex_cli`: the family's native CLI.
    CodexCli,
    Engine(BedrockEngine),
}

impl BedrockEngineSetting {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CodexCli => "codex_cli",
            Self::Engine(engine) => engine.as_str(),
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        if value == "codex_cli" {
            return Some(Self::CodexCli);
        }
        BedrockEngine::parse(value).map(Self::Engine)
    }

    /// The engine this choice selects for a `family` model.
    ///
    /// # Errors
    /// [`BedrockEngineMismatch`] for an explicit engine the family cannot run.
    pub const fn engine_for(
        self,
        family: BedrockFamily,
    ) -> Result<BedrockEngine, BedrockEngineMismatch> {
        match self {
            Self::CodexCli => Ok(family.native_engine()),
            Self::Engine(engine) => engine.for_family(family),
        }
    }
}

/// An engine named for a model family it cannot run (claude_code for GPT,
/// codex for Claude).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BedrockEngineMismatch {
    pub engine: BedrockEngine,
    pub family: BedrockFamily,
}

impl std::fmt::Display for BedrockEngineMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [native, harness] = self.family.valid_engines();
        write!(
            f,
            "{BEDROCK_ENGINE_MISMATCH_CODE}: engine {} cannot run Bedrock {} models; valid engines: {}, {}",
            self.engine.as_str(),
            self.family.as_str(),
            native.as_str(),
            harness.as_str()
        )
    }
}

impl std::error::Error for BedrockEngineMismatch {}

/// Parse a family engine field value (`api_route.bedrock_claude` /
/// `api_route.bedrock_gpt`): `None` for `inherit` or JSON null.
///
/// # Errors
/// A refusal naming the valid values; a wrong-family engine carries
/// [`BEDROCK_ENGINE_MISMATCH_CODE`].
pub fn parse_family_engine(
    family: BedrockFamily,
    value: &serde_json::Value,
) -> Result<Option<BedrockEngine>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let [native, harness] = family.valid_engines();
    let expected = || {
        format!(
            "expected {}, {} or {BEDROCK_ENGINE_INHERIT}",
            native.as_str(),
            harness.as_str()
        )
    };
    let text = value.as_str().ok_or_else(expected)?;
    if text == BEDROCK_ENGINE_INHERIT {
        return Ok(None);
    }
    let engine = BedrockEngine::parse(text).ok_or_else(expected)?;
    engine
        .for_family(family)
        .map(Some)
        .map_err(|mismatch| mismatch.to_string())
}

/// Parse the global [`BEDROCK_ROUTE_FIELD`]: `codex_cli` or `harness`. A
/// family-only engine is refused and pointed at its family field.
///
/// # Errors
/// A refusal naming the valid values.
pub fn parse_global_route(value: &serde_json::Value) -> Result<BedrockEngineSetting, String> {
    let text = value.as_str().ok_or("expected harness or codex_cli")?;
    match BedrockEngineSetting::parse(text) {
        Some(
            setting @ (BedrockEngineSetting::CodexCli
            | BedrockEngineSetting::Engine(BedrockEngine::Harness)),
        ) => Ok(setting),
        Some(BedrockEngineSetting::Engine(engine)) => {
            let family = if engine == BedrockEngine::Codex {
                BedrockFamily::Gpt
            } else {
                BedrockFamily::Claude
            };
            Err(format!(
                "{BEDROCK_ENGINE_MISMATCH_CODE}: {} runs only Bedrock {} models; set {} instead, or use codex_cli or harness here",
                engine.as_str(),
                family.as_str(),
                family.engine_field()
            ))
        }
        None => Err("expected harness or codex_cli".into()),
    }
}

/// Parse a per-model override `api_route.bedrock.<model>` for `model`:
/// codex_cli, codex, claude_code or harness, checked against the model family.
///
/// # Errors
/// A refusal naming the valid values or the typed family mismatch.
pub fn parse_model_engine(
    model: &str,
    value: &serde_json::Value,
) -> Result<BedrockEngineSetting, String> {
    const EXPECTED: &str = "expected codex_cli, codex, claude_code or harness";
    let setting = value
        .as_str()
        .and_then(BedrockEngineSetting::parse)
        .ok_or(EXPECTED)?;
    setting
        .engine_for(BedrockFamily::of(model))
        .map(|_| setting)
        .map_err(|mismatch| mismatch.to_string())
}

/// The engine a new Bedrock launch of `model` runs on. Precedence: the
/// per-model override, then the family field, then the global route. A layer
/// that names an engine the family cannot run is skipped (writes are checked,
/// so this only guards rows from elsewhere).
#[must_use]
pub fn resolve_bedrock_engine(
    model: &str,
    model_override: Option<BedrockEngineSetting>,
    family_engine: Option<BedrockEngine>,
    global: BedrockEngineSetting,
) -> BedrockEngine {
    let family = BedrockFamily::of(model);
    model_override
        .and_then(|setting| setting.engine_for(family).ok())
        .or_else(|| family_engine.and_then(|engine| engine.for_family(family).ok()))
        .or_else(|| global.engine_for(family).ok())
        .unwrap_or_else(|| family.native_engine())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_provider_preserves_non_bedrock_identities() {
        use crate::types::SessionProvider;
        assert_eq!(
            resource_provider_for_route(
                SessionProvider::Harness,
                Some("us.anthropic.claude-opus-5-5"),
                Some("https://endpoint.example.test")
            ),
            SessionProvider::Harness
        );
        for provider in [SessionProvider::Claude, SessionProvider::Harness] {
            assert_eq!(
                resource_provider(provider, Some("us.anthropic.claude-opus-5-5")),
                SessionProvider::Bedrock
            );
            for model in [None, Some("claude-opus-5-5"), Some("other-model")] {
                assert_eq!(resource_provider(provider, model), provider);
            }
        }
        // Claude Code never runs a GPT model, so its spelling bills nothing new.
        assert_eq!(
            resource_provider(SessionProvider::Claude, Some("global.openai.gpt-5.6-sol")),
            SessionProvider::Claude
        );
        for model in ["gpt-5.5", "global.openai.gpt-oss-120b"] {
            assert_eq!(
                resource_provider(SessionProvider::Harness, Some(model)),
                SessionProvider::Harness
            );
        }
        for provider in [
            SessionProvider::Codex,
            SessionProvider::Bedrock,
            SessionProvider::OpenRouter,
        ] {
            assert_eq!(
                resource_provider(provider, Some("us.anthropic.claude-opus-5-5")),
                provider
            );
        }
    }

    /// #5939: the bucket a Harness call bills is Bedrock exactly when its
    /// shared dispatch classification sends it to Bedrock, for either vendor;
    /// an explicit endpoint takes precedence over the model's Bedrock route.
    #[test]
    fn harness_billing_follows_the_shared_dispatch_route_5939() {
        use crate::types::SessionProvider;
        let endpoint = "https://endpoint.example.test/v1";
        for (model, base_url, dispatch) in [
            (
                "global.openai.gpt-5.6-sol",
                None,
                HarnessDispatch::Bedrock(BedrockVendor::OpenAi),
            ),
            (
                "openai.gpt-5.6-sol",
                None,
                HarnessDispatch::Bedrock(BedrockVendor::OpenAi),
            ),
            (
                "us.anthropic.claude-opus-5-5",
                None,
                HarnessDispatch::Bedrock(BedrockVendor::Anthropic),
            ),
            (
                "global.openai.gpt-5.6-sol",
                Some(endpoint),
                HarnessDispatch::ExplicitEndpoint(endpoint),
            ),
            (
                "us.anthropic.claude-opus-5-5",
                Some(endpoint),
                HarnessDispatch::ExplicitEndpoint(endpoint),
            ),
            // An empty endpoint is an unset one (#6984).
            (
                "global.openai.gpt-5.6-sol",
                Some(""),
                HarnessDispatch::Bedrock(BedrockVendor::OpenAi),
            ),
            (
                "us.anthropic.claude-opus-5-5",
                Some(""),
                HarnessDispatch::Bedrock(BedrockVendor::Anthropic),
            ),
            ("gpt-5.5", Some(""), HarnessDispatch::ModelName),
            ("gpt-5.5", None, HarnessDispatch::ModelName),
            ("claude-opus-5-5", None, HarnessDispatch::ModelName),
            (
                "global.openai.gpt-oss-120b",
                None,
                HarnessDispatch::ModelName,
            ),
        ] {
            assert_eq!(
                HarnessDispatch::resolve(model, base_url),
                dispatch,
                "{model}"
            );
            let expected = if matches!(dispatch, HarnessDispatch::Bedrock(_)) {
                SessionProvider::Bedrock
            } else {
                SessionProvider::Harness
            };
            assert_eq!(
                resource_provider_for_route(SessionProvider::Harness, Some(model), base_url),
                expected,
                "{model} {base_url:?}"
            );
        }
    }

    #[test]
    fn classifies_profile_and_foundation_ids() {
        assert_eq!(
            bedrock_vendor("global.openai.gpt-5.6-sol"),
            Some(BedrockVendor::OpenAi)
        );
        assert_eq!(
            bedrock_vendor("us.anthropic.claude-sonnet-5-v1:0"),
            Some(BedrockVendor::Anthropic)
        );
        assert_eq!(
            bedrock_vendor("anthropic.claude-haiku-4-5-20251001-v1:0"),
            Some(BedrockVendor::Anthropic)
        );
        assert_eq!(bedrock_vendor("us.openai.gpt-oss-120b"), None);
        assert_eq!(bedrock_vendor("us.meta.llama4-maverick-v1:0"), None);
        assert_eq!(bedrock_vendor("claude-sonnet-5"), None);
        assert_eq!(bedrock_vendor("gpt-6-astra"), None);
        assert_eq!(bedrock_vendor("openai/gpt-6-astra"), None);
    }

    #[test]
    fn anthropic_name_drops_bedrock_revision_only() {
        assert_eq!(
            anthropic_model_name("us.anthropic.claude-opus-5-5-v1:0"),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            anthropic_model_name("anthropic.claude-haiku-4-5-20251001-v1:0"),
            Some("claude-haiku-4-5-20251001")
        );
        assert_eq!(
            anthropic_model_name("global.anthropic.claude-sonnet-5"),
            Some("claude-sonnet-5")
        );
        assert_eq!(anthropic_model_name("global.openai.gpt-5.6-sol"), None);
    }

    const CLAUDE: &str = "us.anthropic.claude-opus-5-5-v1:0";
    const GPT: &str = "global.openai.gpt-5.6-sol";

    /// #4909: the legacy `codex_cli` means each family's native CLI and
    /// reads back under its own spelling.
    #[test]
    fn legacy_codex_cli_means_native_engine_per_family() {
        let legacy = BedrockEngineSetting::parse("codex_cli").unwrap();
        assert_eq!(legacy.as_str(), "codex_cli");
        assert_eq!(
            legacy.engine_for(BedrockFamily::Claude),
            Ok(BedrockEngine::ClaudeCode)
        );
        assert_eq!(
            legacy.engine_for(BedrockFamily::Gpt),
            Ok(BedrockEngine::Codex)
        );
        assert_eq!(BedrockFamily::of(CLAUDE), BedrockFamily::Claude);
        assert_eq!(
            BedrockFamily::of("bedrock/us.anthropic.claude-sonnet-5"),
            BedrockFamily::Claude
        );
        assert_eq!(BedrockFamily::of(GPT), BedrockFamily::Gpt);
        assert_eq!(
            BedrockFamily::of("us.meta.llama4-maverick-v1:0"),
            BedrockFamily::Gpt
        );
    }

    /// #4909: an engine named for the wrong family is refused with the typed
    /// code and the valid engines.
    #[test]
    fn wrong_family_engine_is_refused_naming_the_valid_engines() {
        let gpt = parse_model_engine(GPT, &serde_json::json!("claude_code")).unwrap_err();
        assert_eq!(
            gpt,
            "bedrock_engine_model_mismatch: engine claude_code cannot run Bedrock gpt models; valid engines: codex, harness"
        );
        let claude = parse_model_engine(CLAUDE, &serde_json::json!("codex")).unwrap_err();
        assert_eq!(
            claude,
            "bedrock_engine_model_mismatch: engine codex cannot run Bedrock claude models; valid engines: claude_code, harness"
        );
        let family =
            parse_family_engine(BedrockFamily::Claude, &serde_json::json!("codex")).unwrap_err();
        assert!(family.starts_with(BEDROCK_ENGINE_MISMATCH_CODE), "{family}");
        let global = parse_global_route(&serde_json::json!("claude_code")).unwrap_err();
        assert!(global.starts_with(BEDROCK_ENGINE_MISMATCH_CODE), "{global}");
        assert!(global.contains(BEDROCK_CLAUDE_ENGINE_FIELD), "{global}");
        assert_eq!(
            parse_family_engine(BedrockFamily::Gpt, &serde_json::json!("bogus")).unwrap_err(),
            "expected codex, harness or inherit"
        );
    }

    #[test]
    fn valid_values_parse() {
        assert_eq!(
            parse_family_engine(BedrockFamily::Claude, &serde_json::json!("claude_code")),
            Ok(Some(BedrockEngine::ClaudeCode))
        );
        assert_eq!(
            parse_family_engine(BedrockFamily::Gpt, &serde_json::json!("inherit")),
            Ok(None)
        );
        assert_eq!(
            parse_family_engine(BedrockFamily::Gpt, &serde_json::Value::Null),
            Ok(None)
        );
        assert_eq!(
            parse_global_route(&serde_json::json!("harness")),
            Ok(BedrockEngineSetting::Engine(BedrockEngine::Harness))
        );
        assert_eq!(
            parse_model_engine(CLAUDE, &serde_json::json!("codex_cli")),
            Ok(BedrockEngineSetting::CodexCli)
        );
        assert_eq!(
            parse_model_engine(GPT, &serde_json::json!("codex")),
            Ok(BedrockEngineSetting::Engine(BedrockEngine::Codex))
        );
    }

    /// #4909: per-model override, then family, then global; Claude in Claude
    /// Code while GPT runs in the Harness under one configuration.
    #[test]
    fn engine_resolution_precedence_and_mixed_families() {
        use BedrockEngine::{ClaudeCode, Codex, Harness};
        let harness = BedrockEngineSetting::Engine(Harness);
        let legacy = BedrockEngineSetting::CodexCli;
        // Mixed: global harness, Claude family pinned to Claude Code.
        assert_eq!(
            resolve_bedrock_engine(CLAUDE, None, Some(ClaudeCode), harness),
            ClaudeCode
        );
        assert_eq!(resolve_bedrock_engine(GPT, None, None, harness), Harness);
        // Legacy global.
        assert_eq!(
            resolve_bedrock_engine(CLAUDE, None, None, legacy),
            ClaudeCode
        );
        assert_eq!(resolve_bedrock_engine(GPT, None, None, legacy), Codex);
        // The model override beats the family field.
        assert_eq!(
            resolve_bedrock_engine(
                GPT,
                Some(BedrockEngineSetting::Engine(Codex)),
                Some(Harness),
                harness
            ),
            Codex
        );
        // A wrong-family layer is skipped.
        assert_eq!(
            resolve_bedrock_engine(
                GPT,
                Some(BedrockEngineSetting::Engine(ClaudeCode)),
                Some(ClaudeCode),
                legacy
            ),
            Codex
        );
    }
}
