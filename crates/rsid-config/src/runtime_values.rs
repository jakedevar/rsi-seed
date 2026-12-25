//! Pure validation of operator runtime configuration values.

/// Normalize a `system_prompt_preset` value: accepts canonical slugs,
/// case-insensitive label aliases (`"Default"`, `"Code Only"`, `"CodeOnly"`,
/// ...), and underscore aliases (`"code_only"`). Returns the canonical
/// kebab-case slug or `None` if unrecognized.
///
/// Used by `RuntimeConfig::update_field` for input validation on the
/// `UpdateDaemonConfig` RPC and by
/// the store's legacy system-prompt importer
/// for legacy `state.json` import.
pub fn normalize_system_prompt_preset(raw: &str) -> Option<&'static str> {
    let lower = raw.to_ascii_lowercase();
    // Normalize underscores AND spaces to hyphens so both "code_only" and
    // "code only" map to "code-only". Also handle the camelCase legacy
    // label "codeonly" (collapsed lowercase of TUI enum variant "CodeOnly").
    let normalized = lower.replace('_', "-").replace(' ', "-");
    match normalized.as_str() {
        "default" => Some("default"),
        "concise" => Some("concise"),
        "code-only" | "codeonly" => Some("code-only"),
        "caveman" => Some("caveman"),
        _ => None,
    }
}

/// Most models Claude Code accepts in `--fallback-model` (#2762).
pub const CLAUDE_FALLBACK_MODELS_MAX: usize = 3;
/// Longest accepted model name in the fallback chain.
const CLAUDE_FALLBACK_MODEL_MAX_LEN: usize = 128;
/// The recorded OpenRouter spend ceiling (#3154), read as one consistent value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OpenRouterSpendConfig {
    pub cap_usd: f64,
    pub warn_pct: u8,
    /// `(account total_usage at arming, arming time)`.
    pub baseline: Option<(f64, chrono::DateTime<chrono::Utc>)>,
}

/// Largest accepted `claude_max_budget_usd` (a typo guard, not a policy).
pub const CLAUDE_MAX_BUDGET_USD_LIMIT: f64 = 100_000.0;

/// Validate the operator's Claude fallback chain (#2762). Accepts the
/// comma-separated text the TUI editor writes, or a JSON array of strings; an
/// empty text, `null` or `[]` is the empty chain (no flag). Names are trimmed;
/// empty segments are dropped; more than [`CLAUDE_FALLBACK_MODELS_MAX`] names,
/// a duplicate or a name with a character outside `[A-Za-z0-9._:\[\]-]` is
/// refused (a comma or space inside one name would split the argv value).
///
/// # Errors
/// The value is not an acceptable chain.
pub fn normalize_claude_fallback_models(value: &serde_json::Value) -> Result<Vec<String>, String> {
    let raw: Vec<String> = match value {
        serde_json::Value::Null => Vec::new(),
        serde_json::Value::String(text) => text.split(',').map(str::to_string).collect(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    "expected a comma-separated string or an array of strings".to_string()
                })
            })
            .collect::<Result<_, _>>()?,
        _ => return Err("expected a comma-separated string or an array of strings".into()),
    };
    let mut chain: Vec<String> = Vec::new();
    for name in raw {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if name.len() > CLAUDE_FALLBACK_MODEL_MAX_LEN
            || !name.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '[' | ']' | '-')
            })
        {
            return Err(format!(
                "invalid fallback model name {name:?}: use letters, digits and . _ : [ ] - only"
            ));
        }
        if chain.iter().any(|existing| existing == name) {
            return Err(format!("fallback model {name:?} is listed twice"));
        }
        chain.push(name.to_string());
    }
    if chain.len() > CLAUDE_FALLBACK_MODELS_MAX {
        return Err(format!(
            "at most {CLAUDE_FALLBACK_MODELS_MAX} fallback models (got {})",
            chain.len()
        ));
    }
    Ok(chain)
}

/// Validate `claude_max_budget_usd` (#2762): a finite number of USD in
/// `0..=`[`CLAUDE_MAX_BUDGET_USD_LIMIT`], as a JSON number or numeric text
/// #8871: the TUI text editor writes text; empty text is `0`, unset.
///
/// # Errors
/// The value is not an acceptable budget.
pub fn parse_claude_max_budget_usd(value: &serde_json::Value) -> Result<f64, String> {
    let number = match value {
        serde_json::Value::Null => 0.0,
        serde_json::Value::Number(n) => n.as_f64().ok_or("expected a number of USD")?,
        serde_json::Value::String(text) if text.trim().is_empty() => 0.0,
        serde_json::Value::String(text) => text
            .trim()
            .trim_start_matches('$')
            .parse::<f64>()
            .map_err(|_| "expected a number of USD, such as 5 or 2.50".to_string())?,
        _ => return Err("expected a number of USD".into()),
    };
    if !number.is_finite() || !(0.0..=CLAUDE_MAX_BUDGET_USD_LIMIT).contains(&number) {
        return Err(format!(
            "expected USD in 0..={CLAUDE_MAX_BUDGET_USD_LIMIT} (0 uses the built-in default)"
        ));
    }
    Ok(number)
}

/// Validate `openrouter_spend_cap_usd` (#3154): a finite number of USD in
/// `0..=`[`rsi_common::openrouter_spend::SPEND_CAP_USD_LIMIT`], as a JSON number
/// or numeric text (the TUI text editor writes text; empty text is `0`, off).
///
/// # Errors
/// The value is not an acceptable cap.
pub fn parse_openrouter_spend_cap_usd(value: &serde_json::Value) -> Result<f64, String> {
    let number = match value {
        serde_json::Value::Null => 0.0,
        serde_json::Value::Number(n) => n.as_f64().ok_or("expected a number of USD")?,
        serde_json::Value::String(text) if text.trim().is_empty() => 0.0,
        serde_json::Value::String(text) => text
            .trim()
            .trim_start_matches('$')
            .parse::<f64>()
            .map_err(|_| "expected a number of USD, such as 100 or 12.50".to_string())?,
        _ => return Err("expected a number of USD".into()),
    };
    let limit = rsi_common::openrouter_spend::SPEND_CAP_USD_LIMIT;
    if !number.is_finite() || !(0.0..=limit).contains(&number) {
        return Err(format!("expected USD in 0..={limit} (0 turns the cap off)"));
    }
    Ok(number)
}

/// Validate `openrouter_spend_warn_pct` (#3154): a whole percent in `1..=100`,
/// as a JSON number or text (`80`, `80%`).
///
/// # Errors
/// The value is not an acceptable percent.
pub fn parse_openrouter_spend_warn_pct(value: &serde_json::Value) -> Result<u8, String> {
    let number = match value {
        serde_json::Value::Number(n) => n.as_f64().ok_or("expected a percent")?,
        serde_json::Value::String(text) => text
            .trim()
            .trim_end_matches('%')
            .parse::<f64>()
            .map_err(|_| "expected a percent, such as 80".to_string())?,
        _ => return Err("expected a percent".into()),
    };
    if !number.is_finite() || number.fract() != 0.0 || !(1.0..=100.0).contains(&number) {
        return Err("expected a whole percent in 1..=100".into());
    }
    Ok(number as u8)
}

/// Decode the store text representation of a runtime setting. String fields
/// preserve their literal text; nullable endpoints and typed values retain
/// their existing JSON semantics. This helper has no store dependency.
pub fn daemon_setting_text_to_json(field: &str, raw: &str) -> serde_json::Value {
    if field.starts_with("api_route.openrouter") || field.starts_with("api_route.bedrock") {
        return if raw == "null" {
            serde_json::Value::Null
        } else {
            serde_json::Value::String(raw.to_string())
        };
    }
    match field {
        "title_model_base_url"
        | "memory_model_fallback_base_url"
        | "session_summary_model_base_url"
        | "stall_classifier_model_base_url"
        | "dream_model_base_url"
        | "prompt_compile_model_base_url" => {
            if raw == "null" {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(raw.to_string())
            }
        }
        "title_model_local"
        | "title_model_provider"
        | "title_model_fallback"
        | "memory_model_local"
        | "memory_model_fallback"
        | "memory_model_fallback_provider"
        | "session_summary_model"
        | "session_summary_model_provider"
        | "dream_model"
        | "dream_model_provider"
        | "prompt_compile_model_local"
        | "prompt_compile_model_provider"
        | "codex_sandbox_mode"
        | "claude_config_isolation"
        | "claude_prompt_cache_ttl"
        | "worker_fs_isolation"
        | "codex_config_isolation"
        | "claude_subagent_model"
        | "codex_subagent_model"
        | "claude_fallback_models"
        | "harness_skills_families"
        | "harness_compaction_reset"
        | "decision_duplicate_issue"
        | "harness_recall_families"
        | "bench.docker_hosts"
        | "bench.laptop_host"
        | "openrouter_spend_armed_at"
        | "provider_skill_delivery"
        | "system_prompt_preset"
        | "editing_mode"
        | "stall_classifier_model"
        | "stall_classifier_model_provider"
        // Issue #35. A bare effort name is not valid JSON, so without this arm
        // it would only survive by falling through the `_` arm's error
        // recovery. Listing it keeps the intent explicit.
        | "orchestration_max_child_effort" => serde_json::Value::String(raw.to_string()),
        _ => {
            serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::daemon_setting_text_to_json;
    use serde_json::json;

    #[test]
    fn persisted_setting_decoder_preserves_text_and_typed_values() {
        for (field, raw, expected) in [
            ("title_model_provider", "42", json!("42")),
            ("orchestration_max_child_effort", "high", json!("high")),
            ("title_model_base_url", "null", json!(null)),
            ("api_route.openrouter.model", "false", json!("false")),
            ("api_route.bedrock.model", "null", json!(null)),
            ("memory_enabled", "false", json!(false)),
            ("worker_limit", "42", json!(42)),
            ("unknown_field", "[1,2]", json!([1, 2])),
            (
                "unknown_field",
                "legacy bare text",
                json!("legacy bare text"),
            ),
        ] {
            assert_eq!(
                daemon_setting_text_to_json(field, raw),
                expected,
                "{field}: {raw}"
            );
        }
    }
}
