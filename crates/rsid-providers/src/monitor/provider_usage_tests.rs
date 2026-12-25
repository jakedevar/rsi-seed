//! Provider stream events read through the monitor's usage extractors (#1021
//! P3). The producers live in `rsid-providers` (Codex exec stream, transcript
//! replay, live context reader, app-server notifications); the extractors live
//! here, so these end-to-end checks moved with the side that consumes them.

use std::io::Write;

use serde_json::json;

use crate::codex::live_context::LiveContextReader;
use crate::codex::{
    CodexTranscriptBoundary, latest_codex_context_event_from_transcript,
    map_codex_json_to_stream_event,
};
use crate::codex_app_server::map_token_usage_notification;

#[test]
fn test_turn_completed_ignores_cached_for_turn_metrics() {
    // Codex cached_input_tokens is cumulative provider telemetry, not an
    // additive live-context cache field. Keep only the non-cached remainder
    // and intentionally omit cache fields so extract_token_usage marks the
    // reading Partial.
    let value = serde_json::json!({
        "type": "turn.completed",
        "usage": {
            "input_tokens": 50000,
            "cached_input_tokens": 40000,
            "output_tokens": 5000,
            "reasoning_output_tokens": 1200,
        }
    });
    let mut thread_id = Some("thread-123".to_string());
    let event = map_codex_json_to_stream_event(&value, &mut thread_id).unwrap();

    assert_eq!(event.event_type, "result");
    assert_eq!(event.data.get("subtype").unwrap(), "turn_completed");

    let usage = event.data.get("usage").unwrap();
    // Non-cached portion: 50000 - 40000 = 10000
    assert_eq!(usage.get("input_tokens").unwrap(), 10000);
    assert!(usage.get("cache_creation_input_tokens").is_none());
    assert!(usage.get("cache_read_input_tokens").is_none());
    assert_eq!(usage.get("output_tokens").unwrap(), 5000);

    let extracted = super::extract_token_usage(&event).unwrap();
    assert_eq!(extracted.total_input, 10000);
    assert_eq!(
        extracted.confidence,
        rsi_common::types::ContextUsageConfidence::Partial
    );
}

#[test]
fn test_event_msg_token_count_maps_current_window_usage() {
    let value = serde_json::json!({
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "info": {
                "total_token_usage": {
                    "input_tokens": 422282u64,
                    "cached_input_tokens": 331904u64,
                    "output_tokens": 9366u64,
                    "total_tokens": 431648u64,
                },
                "last_token_usage": {
                    "input_tokens": 92833u64,
                    "cached_input_tokens": 84864u64,
                    "output_tokens": 261u64,
                    "total_tokens": 93094u64,
                },
                "model_context_window": 258400u64,
            }
        }
    });
    let mut thread_id = Some("thread-token-count".to_string());
    let event = map_codex_json_to_stream_event(&value, &mut thread_id).unwrap();

    assert_eq!(event.event_type, "codex_token_count");
    assert_eq!(
        event
            .data
            .get("provider_event_type")
            .and_then(|v| v.as_str()),
        Some("event_msg.token_count")
    );
    let usage = super::extract_codex_context_usage(&event).unwrap();
    assert_eq!(usage.context_tokens, 93_094);
    assert_eq!(usage.output_tokens, 261);
    assert_eq!(usage.context_window, Some(258_400));
    assert_eq!(usage.cache_read_tokens, Some(84_864));
}

#[test]
fn transcript_token_count_uses_latest_current_window_usage() {
    let tempdir = tempfile::tempdir().unwrap();
    let transcript = tempdir.path().join("rollout-thread-123.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-123\"}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"total_tokens\":93094,\"output_tokens\":261},\"model_context_window\":258400}}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"total_tokens\":130492,\"output_tokens\":640},\"model_context_window\":258400}}}\n"
        ),
    )
    .unwrap();

    let event = latest_codex_context_event_from_transcript(&transcript, "thread-123")
        .expect("latest token count should be forwarded");
    assert_eq!(event.event_type, "codex_token_count");
    assert_eq!(
        event
            .data
            .get("provider_event_type")
            .and_then(|value| value.as_str()),
        Some("session_transcript.event_msg.token_count")
    );

    let usage = super::extract_codex_context_usage(&event).unwrap();
    assert_eq!(usage.context_tokens, 130_492);
    assert_eq!(usage.output_tokens, 640);
    assert_eq!(usage.context_window, Some(258_400));
}

#[test]
fn test_turn_completed_context_input_is_uncached_and_prompt_total_is_raw() {
    // Context/input accounting takes the uncached remainder only; the raw
    // prompt (cached included) is a separate metric-only field and the
    // cumulative cached count never becomes a cache-read or context value.
    let value = serde_json::json!({
        "type": "turn.completed",
        "usage": {
            "input_tokens": 90_000u64,
            "cached_input_tokens": 70_000u64,
            "output_tokens": 300u64,
        }
    });
    let mut thread_id = Some("thread-per-turn".to_string());
    let event = map_codex_json_to_stream_event(&value, &mut thread_id).unwrap();
    let usage = event.data.get("usage").unwrap();
    assert_eq!(usage.get("input_tokens").unwrap(), 20_000);
    assert_eq!(usage.get("prompt_tokens_total").unwrap(), 90_000);
    assert!(usage.get("cache_read_input_tokens").is_none());

    let extracted = super::extract_token_usage(&event).unwrap();
    assert_eq!(extracted.total_input, 20_000);
    assert_eq!(extracted.cache_read, 0);
    assert_eq!(extracted.prompt_tokens_total, 90_000);
}

#[test]
fn test_turn_completed_cumulative_cache_does_not_become_context() {
    // Regression fixture from real Codex telemetry: adding cached_input_tokens
    // produced a 16M-token numerator and clamped the UI to 100%.
    let value = serde_json::json!({
        "type": "turn.completed",
        "usage": {
            "input_tokens": 16_776_424u64,
            "cached_input_tokens": 16_574_592u64,
            "output_tokens": 37_298u64,
        }
    });
    let mut thread_id = Some("thread-cumulative-cache".to_string());
    let event = map_codex_json_to_stream_event(&value, &mut thread_id).unwrap();

    let extracted = super::extract_token_usage(&event).unwrap();
    assert_eq!(extracted.input, 201_832);
    assert_eq!(extracted.cache_read, 0);
    assert_eq!(extracted.total_input, 201_832);
}

#[test]
fn live_context_recorded_manager_trace_preserves_cached_and_compaction_totals() {
    let trace = include_str!("../codex/fixtures/manager-context.sanitized.jsonl");
    let mut file = tempfile::NamedTempFile::new().unwrap();
    let mut reader = LiveContextReader::new(&CodexTranscriptBoundary::Fresh);
    let mut samples = Vec::new();
    for line in trace.lines() {
        writeln!(file, "{line}").unwrap();
        if let Some(event) = reader.read_path(file.path(), "thread").unwrap() {
            let usage = super::extract_codex_context_usage(&event).unwrap();
            assert_eq!(usage.context_window, Some(258_400));
            samples.push(usage.context_tokens);
        }
    }
    assert_eq!(samples.len(), 90);
    assert_eq!(samples[0], 23_433);
    assert!(samples.windows(2).any(|w| w == [224_418, 14_589]));
    assert!(samples.contains(&85_558));
    assert_eq!(samples.last(), Some(&148_049));
}

#[test]
fn token_usage_notification_normalizes_current_window_usage() {
    let event = map_token_usage_notification(&json!({
        "threadId": "thread-123",
        "turnId": "turn-123",
        "tokenUsage": {
            "total": { "totalTokens": 686719 },
            "last": { "totalTokens": 130492, "outputTokens": 640 },
            "modelContextWindow": 258400,
        }
    }))
    .expect("valid current-window notification");

    assert_eq!(event.event_type, "codex_token_count");
    let usage = super::extract_codex_context_usage(&event).unwrap();
    assert_eq!(usage.context_tokens, 130_492);
    assert_eq!(usage.output_tokens, 640);
    assert_eq!(usage.context_window, Some(258_400));
}
