pub use rsid_config::store_support::provider_defaults::*;

#[cfg(test)]
mod provider_auth_class_tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn observed_and_documented_login_texts_are_login_required() {
        for text in [
            // Observed: a logged-out `claude -p`.
            "Not logged in \u{b7} Please run /login",
            // Documented on expiry (CC-AUTH).
            "Login expired \u{b7} Please run /login",
            // Observed: a logged-out `codex exec` ends on this, usually riding
            // a 401, and the missing login wins.
            "Missing bearer or basic authentication in header",
            "unexpected status 401 Unauthorized: Missing bearer or basic authentication in header",
            "provider_login_required",
        ] {
            assert_eq!(
                classify_provider_auth_text(text),
                Some(ProviderAuthClass::LoginRequired),
                "{text}"
            );
            assert!(is_provider_auth_failure_text(text), "{text}");
        }
        assert_eq!(
            ProviderAuthClass::LoginRequired.stop_reason(),
            "provider_error:provider_login_required"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_rejected_credential_stays_provider_auth_invalid() {
        for text in [
            "unexpected status 401 Unauthorized: Incorrect API key",
            "workspace routing discovery unauthorized (401)",
            "invalidated oauth token",
            "provider_auth_invalid",
        ] {
            assert_eq!(
                classify_provider_auth_text(text),
                Some(ProviderAuthClass::AuthInvalid),
                "{text}"
            );
        }
        assert_eq!(
            ProviderAuthClass::AuthInvalid.stop_reason(),
            PROVIDER_AUTH_INVALID_STOP_REASON
        );
        for text in [
            "unexpected status 429 Too Many Requests",
            "Selected model is at capacity.",
        ] {
            assert_eq!(classify_provider_auth_text(text), None, "{text}");
            assert!(!is_provider_auth_failure_text(text), "{text}");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn api_retry_errors_map_to_login_credential_and_billing_classes() {
        for (error, class) in [
            ("authentication_failed", ProviderAuthClass::LoginRequired),
            ("oauth_org_not_allowed", ProviderAuthClass::AuthInvalid),
            ("account_on_hold", ProviderAuthClass::AuthInvalid),
            ("billing_error", ProviderAuthClass::Billing),
        ] {
            assert_eq!(classify_api_retry_error(error), Some(class), "{error}");
        }
        assert_eq!(classify_api_retry_error("rate_limit"), None);
        assert_eq!(
            ProviderAuthClass::Billing.stop_reason(),
            "provider_error:provider_billing_error"
        );
        // The login class is never a capacity or model refusal.
        assert!(!is_provider_capacity_stop_reason(
            PROVIDER_LOGIN_REQUIRED_STOP_REASON
        ));
        assert_eq!(
            model_unavailable_in_text("Not logged in \u{b7} Please run /login"),
            None
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn claude_usage_limit_texts_are_recognized_and_other_errors_are_not() {
        for text in [
            // Observed verbatim (#6860, CLI 2.1.319).
            "You've hit your weekly limit \u{b7} resets Nov 16, 5am (America/Los_Angeles)",
            "You've hit your session limit \u{b7} resets 3pm (Europe/Berlin)",
            "You\u{2019}ve hit your 5-hour limit \u{b7} resets 3am",
            "  You've hit your limit",
            "Claude AI usage limit reached|1794834000",
        ] {
            assert!(is_claude_usage_limit_text(text), "{text}");
        }
        for text in [
            "",
            "API Error: 429 rate_limit_error: Number of request tokens has exceeded your per-minute rate limit",
            "Prompt is too long",
            "Not logged in \u{b7} Please run /login",
            "The worker said: you've hit your weekly limit, so wait",
        ] {
            assert!(!is_claude_usage_limit_text(text), "{text}");
        }
        assert!(is_usage_limit_stop_reason(PROVIDER_USAGE_LIMIT_STOP_REASON));
        assert!(is_usage_limit_stop_reason(CODEX_USAGE_LIMIT_STOP_REASON));
        assert!(!is_usage_limit_stop_reason("success"));
        assert!(!is_provider_capacity_stop_reason(
            PROVIDER_USAGE_LIMIT_STOP_REASON
        ));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn claude_api_error_texts_map_to_their_provider_error_class() {
        use ClaudeApiErrorClass::{Auth, Credit, NetworkBlock, RateLimit};
        for (text, class) in [
            // Observed verbatim (hub #7044): Cloudflare answered the call.
            (
                "Failed to authenticate. API Error: 403 Attention Required! | Cloudflare",
                NetworkBlock,
            ),
            (
                "API Error: 403 <html>Cloudflare Ray ID</html>",
                NetworkBlock,
            ),
            (
                "Failed to authenticate. API Error: 401 Invalid bearer token",
                Auth,
            ),
            ("Failed to authenticate. API Error: 403 Forbidden", Auth),
            ("Failed to authenticate", Auth),
            ("API Error: 402 Payment Required", Credit),
            ("API Error: 429 rate_limit_error", RateLimit),
        ] {
            assert_eq!(classify_claude_api_error_text(text), Some(class), "{text}");
        }
        assert_eq!(classify_claude_api_error_text(""), None);
        assert_eq!(
            classify_claude_api_error_text("API Error: 500 Internal server error"),
            None
        );
        assert_eq!(
            NetworkBlock.stop_reason(),
            "provider_error:provider_network_block"
        );
        assert_eq!(
            RateLimit.stop_reason(),
            "provider_error:provider_rate_limited"
        );
        assert_eq!(Credit.stop_reason(), PROVIDER_BILLING_ERROR_STOP_REASON);
        assert_eq!(Auth.stop_reason(), PROVIDER_AUTH_INVALID_STOP_REASON);
        for class in [Auth, NetworkBlock, Credit, RateLimit] {
            assert!(!is_provider_capacity_stop_reason(class.stop_reason()));
        }
    }
}
