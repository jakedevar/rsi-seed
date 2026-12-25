pub mod anthropic;
pub mod anthropic_thinking;
pub mod input_schema;
pub mod openai_api;
pub mod openai_responses;
pub mod responses_reasoning;

/// Whether reasoning details are one protocol's stored turn layout: Messages
/// thinking blocks (#7281) or Responses output items (#7289). Each is replayed
/// only on its own route and stripped by any history edit; Chat Completions
/// reasoning details (#3170) are neither.
pub fn is_turn_layout(details: &[serde_json::Value]) -> bool {
    anthropic_thinking::is_content_layout(details) || responses_reasoning::is_output_layout(details)
}
