//! The fixed front of one Harness model request (#7504).
//!
//! "The front" is what a provider's prompt cache can reuse from one call to the
//! next: the system prompt, the ordered tool list, and the request settings that
//! decide whether the cached prefix still matches (tool choice, effort). The
//! Harness loop records it on every model call's ledger row, so a report can show
//! the tool-list size per call, why the front changed and which tools were
//! called. Observation only: nothing in admission, settlement or routing reads it.

use serde::{Deserialize, Serialize};

/// Why a request's front differs from the previous request of the same run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontChange {
    /// The first request the session recorded: no earlier front on its ledger
    /// (#7529; a later launch compares against the previous turn).
    Initial,
    /// Tools were appended after the earlier ones, which kept their order (an
    /// MCP or deferred-tool reveal).
    ToolReveal,
    /// Tools were removed, reordered or redefined.
    ToolsChanged,
    /// The system prompt changed.
    SystemPrompt,
    /// Only the reasoning effort changed.
    Effort,
    /// The wrap-up turn narrowed the tools or set tool choice to none.
    WrapUp,
    /// The final-answer retry dropped the tools and lowered the effort.
    FinalAnswerRetry,
    /// The length-stop retry lowered the effort.
    LengthRetry,
    /// The provider refused its hosted tools, so the step was restarted with
    /// the native ones.
    HostedFallback,
    /// Between turns, only the role-scoped control tools changed: the caller's
    /// roles changed (#7508, #7529).
    Role,
    /// The first request after a context reset (#7487): the front itself is
    /// kept, but the cached conversation restarts after it.
    Reset,
}

impl FrontChange {
    /// The stored value, the same as the serde name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::ToolReveal => "tool_reveal",
            Self::ToolsChanged => "tools_changed",
            Self::SystemPrompt => "system_prompt",
            Self::Effort => "effort",
            Self::WrapUp => "wrap_up",
            Self::FinalAnswerRetry => "final_answer_retry",
            Self::LengthRetry => "length_retry",
            Self::HostedFallback => "hosted_fallback",
            Self::Role => "role",
            Self::Reset => "reset",
        }
    }
}

/// The front of one model request, as recorded on its ledger row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRequestFront {
    /// Tools the request advertises, hosted tools included.
    pub tool_count: u32,
    /// Bytes of the tool definitions as sent: name, description and parameter
    /// schema (or freeform definition) of each tool. Each wire format adds a
    /// small fixed wrapper per tool on top.
    pub tool_spec_bytes: u64,
    /// `sha256:<hex>` over the system prompt, the ordered tool definitions, the
    /// tool choice and the effort.
    pub fingerprint: String,
    /// Why the front changed since the run's previous request, or `reset` on the
    /// first request after a context reset (#7487); `None` when neither.
    pub change: Option<FrontChange>,
    /// The ordered tool names, carried only when `change` is set, so the report
    /// can name the tools a session was offered and never called.
    pub tool_names: Option<Vec<String>>,
}

/// The session's last ordinary front on the ledger, read at launch so the
/// first request of a turn names its change against the previous turn (#7529).
/// The ledger keeps no component digests, so the comparison uses the names and
/// the definition size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviousFront {
    pub fingerprint: String,
    pub tool_names: Vec<String>,
    pub tool_spec_bytes: Option<u64>,
}

/// What a Harness model call records on its ledger row besides its usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallTelemetry {
    /// The request's front, recorded before it is sent.
    Front(ModelRequestFront),
    /// The names of the tools the response called, in order, recorded when the
    /// response arrives with at least one call.
    CalledTools(Vec<String>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_change_values_match_serde() {
        for change in [
            FrontChange::Initial,
            FrontChange::ToolReveal,
            FrontChange::ToolsChanged,
            FrontChange::SystemPrompt,
            FrontChange::Effort,
            FrontChange::WrapUp,
            FrontChange::FinalAnswerRetry,
            FrontChange::LengthRetry,
            FrontChange::HostedFallback,
            FrontChange::Role,
            FrontChange::Reset,
        ] {
            assert_eq!(
                serde_json::to_value(change).unwrap(),
                serde_json::Value::String(change.as_str().to_string())
            );
        }
    }
}
