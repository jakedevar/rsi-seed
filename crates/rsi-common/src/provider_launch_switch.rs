//! #8701: the operator's per-provider launch switch, one persisted bool daemon field per provider (true = on, the default).

use crate::types::SessionProvider;

pub const FIELD_PREFIX: &str = "provider_launch.";

pub const PROVIDER_SWITCHED_OFF: &str = "provider_switched_off";

pub const FIELDS: [(SessionProvider, &str); 9] = [
    (SessionProvider::Claude, "provider_launch.claude"),
    (SessionProvider::Codex, "provider_launch.codex"),
    (SessionProvider::Pioneer, "provider_launch.pioneer"),
    (SessionProvider::OpenRouter, "provider_launch.openrouter"),
    (SessionProvider::Bedrock, "provider_launch.bedrock"),
    (SessionProvider::Local, "provider_launch.local"),
    (SessionProvider::Antigravity, "provider_launch.antigravity"),
    (
        SessionProvider::CodexAppServer,
        "provider_launch.codex_app_server",
    ),
    (SessionProvider::Harness, "provider_launch.harness"),
];

#[must_use]
pub fn field(provider: SessionProvider) -> Option<&'static str> {
    FIELDS
        .iter()
        .find(|(each, _)| *each == provider)
        .map(|(_, field)| *field)
}

#[must_use]
pub fn provider_of(field: &str) -> Option<SessionProvider> {
    FIELDS
        .iter()
        .find(|(_, each)| *each == field)
        .map(|(provider, _)| *provider)
}

/// # Errors
/// A fixed message when the value is not a bool.
pub fn parse_on(value: &serde_json::Value) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| "expected bool (true = on, false = off)".to_string())
}

/// Example: `[("provider_launch.codex", "false")]` switches Codex off; a row that is not `false` leaves its provider on.
#[must_use]
pub fn switched_off_from_rows<'a>(
    rows: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<SessionProvider> {
    let mut off = Vec::new();
    for (key, value) in rows {
        if let Some(provider) = provider_of(key)
            && value.trim() == "false"
            && !off.contains(&provider)
        {
            off.push(provider);
        }
    }
    off
}

#[must_use]
pub fn refusal(provider: SessionProvider) -> String {
    let field = field(provider).unwrap_or(FIELD_PREFIX);
    format!(
        "{PROVIDER_SWITCHED_OFF}: provider {provider:?} is switched off by the operator \
         ({field}=false); launch a provider that is on, or switch it on in Settings"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_provider_has_one_field_and_the_fields_round_trip_8701() {
        for name in SessionProvider::CANONICAL_NAMES {
            let provider = SessionProvider::parse_name(name).unwrap();
            let field = field(provider).unwrap();
            assert!(field.starts_with(FIELD_PREFIX), "{field}");
            assert_eq!(provider_of(field), Some(provider));
        }
        assert_eq!(FIELDS.len(), SessionProvider::CANONICAL_NAMES.len());
        assert_eq!(provider_of("provider_launch.gemini"), None);
    }

    #[test]
    fn only_a_false_row_switches_a_provider_off_and_values_must_be_bool_8701() {
        let rows = [
            ("provider_launch.codex", "false"),
            ("provider_launch.claude", "true"),
            ("provider_launch.openrouter", "garbage"),
            ("provider_launch.unknown", "false"),
            ("provider_launch.codex", "false"),
        ];
        assert_eq!(switched_off_from_rows(rows), vec![SessionProvider::Codex]);
        assert_eq!(parse_on(&json!(false)), Ok(false));
        assert_eq!(parse_on(&json!(true)), Ok(true));
        assert!(parse_on(&json!("off")).is_err());
        let reason = refusal(SessionProvider::Codex);
        assert!(reason.starts_with(PROVIDER_SWITCHED_OFF), "{reason}");
        assert!(reason.contains("provider_launch.codex=false"), "{reason}");
    }
}
