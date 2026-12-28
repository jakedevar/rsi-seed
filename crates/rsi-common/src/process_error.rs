//! #9761: what the daemon stores about a provider's `process_error`, shared by
//! its writer and the clients that read it.

use crate::agent_session_events::provider_diagnostic_metadata;

/// Metadata key of the session stop reason that names a stored error's class.
pub const STOP_REASON_METADATA_KEY: &str = "stop_reason";

/// Provider text with every credential shape the existing redactors know
/// replaced: live session bearers, registry and AWS values, then provider keys,
/// tokens and `secret=value` pairs. Provider text goes through this before it is
/// stored or logged.
#[must_use]
pub fn redact(text: &str) -> String {
    let registry = crate::credential_file_guard::redact_registry_credentials(text);
    let aws = crate::credential_redaction::redact_aws_credentials(&registry);
    crate::daemon_handoff::redact_secrets(&aws)
}

/// Metadata of the row that keeps one `process_error`.
#[must_use]
pub fn metadata(source: &str, terminal: bool, stop_reason: &str) -> serde_json::Value {
    let mut metadata = provider_diagnostic_metadata(source, terminal);
    metadata["is_error"] = true.into();
    metadata[STOP_REASON_METADATA_KEY] = stop_reason.into();
    metadata
}
