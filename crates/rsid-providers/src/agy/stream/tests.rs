//! #7473: the agy 1.5.13 stream decoder against captured fixture streams
//! (`../fixtures/turn.ndjson`, `resume.ndjson`; `empty_result.ndjson`
//! reproduces the reported soft-denial shape).
use super::{AGY_EMPTY_RESULT, AGY_NO_RESULT, AGY_TURN_FAILED, AgyStreamDecoder, raw_event};
use crate::claude::StreamEvent;

const TURN: &str = include_str!("../fixtures/turn.ndjson");
const RESUME: &str = include_str!("../fixtures/resume.ndjson");
const EMPTY_RESULT: &str = include_str!("../fixtures/empty_result.ndjson");

fn decode_all(stream: &str) -> Vec<StreamEvent> {
    let mut decoder = AgyStreamDecoder::default();
    let mut events: Vec<StreamEvent> = stream
        .lines()
        .flat_map(|line| decoder.decode(raw_event(line)))
        .collect();
    events.extend(decoder.finish());
    events
}

fn kinds(events: &[StreamEvent]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event.event_type.as_str())
        .collect()
}

#[test]
fn normal_turn_fixture_maps_tools_text_usage_and_conversation_id() {
    let events = decode_all(TURN);
    assert_eq!(
        kinds(&events),
        ["system", "tool_use", "tool_result", "assistant", "result"]
    );
    let id = "ac29c5fc-1c8f-496d-b8e1-8f24508f50b6";
    assert_eq!(events[0].data["session_id"], id);
    assert_eq!(events[0].data["model"], "gemini-3.8-flash-low");
    assert_eq!(events[1].data["name"], "run_command");
    assert_eq!(
        events[1].data["input"]["CommandLine"],
        "find . -maxdepth 1 -type f | wc -l"
    );
    assert_eq!(events[2].data["tool_use_id"], events[1].data["id"]);
    assert_eq!(events[2].data["is_error"], false);
    assert!(
        events[2].data["content"]
            .as_str()
            .unwrap()
            .contains("Command output:\n2")
    );
    assert_eq!(events[3].data["message"]["content"][0]["text"], "2");
    let result = &events[4].data;
    assert_eq!(result["session_id"], id);
    assert_eq!(result["result"], "2\n");
    assert_eq!(result["usage"]["input_tokens"], 8874 + 2178);
    assert_eq!(result["usage"]["output_tokens"], 51);
    assert_eq!(result["usage"]["cache_read_input_tokens"], 6833);
    assert_eq!(result["usage"]["context_input_tokens"], 2178 + 6833);
}

#[test]
fn resume_fixture_joins_deltas_and_counts_only_this_turns_usage() {
    let events = decode_all(RESUME);
    assert_eq!(kinds(&events), ["system", "assistant", "result"]);
    let id = "ac29c5fc-1c8f-496d-b8e1-8f24508f50b6";
    assert_eq!(events[0].data["session_id"], id);
    assert_eq!(events[1].data["message"]["content"][0]["text"], "2");
    // `result.usage` covers the whole conversation (13301 input tokens);
    // the turn's own steps used 2249.
    assert_eq!(events[2].data["usage"]["input_tokens"], 2249);
    assert_eq!(events[2].data["usage"]["cache_read_input_tokens"], 6977);
    assert_eq!(events[2].data["usage"]["context_input_tokens"], 2249 + 6977);
    assert_eq!(events[2].data["session_id"], id);
}

#[test]
fn empty_result_fixture_is_a_typed_failure() {
    let events = decode_all(EMPTY_RESULT);
    assert_eq!(kinds(&events), ["system", "process_error"]);
    let failure = &events[1].data;
    assert_eq!(failure["error_class"], AGY_EMPTY_RESULT);
    assert_eq!(failure["terminal"], true);
    assert_eq!(failure["source"], "agy_event");
}

#[test]
fn error_result_and_missing_result_are_typed_failures() {
    let error = r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"model gemini-3.5-flash backend unavailable","num_turns":0}}"#;
    let events = decode_all(error);
    assert_eq!(kinds(&events), ["process_error"]);
    assert_eq!(events[0].data["error_class"], AGY_TURN_FAILED);
    assert!(
        events[0].data["error"]
            .as_str()
            .unwrap()
            .contains("gemini-3.5-flash")
    );

    let first_line = TURN.lines().next().unwrap();
    let events = decode_all(first_line);
    assert_eq!(kinds(&events), ["system", "process_error"]);
    assert_eq!(events[1].data["error_class"], AGY_NO_RESULT);
    assert_eq!(events[1].data["terminal"], true);
}

#[test]
fn invalid_model_selection_is_its_own_non_retryable_class_8786() {
    let refusal = r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection (--model \"gemini-4-neon-xhigh\" --effort \"high\"): --model gemini-4-neon-xhigh conflicts with --effort=high","num_turns":0}}"#;
    let events = decode_all(refusal);
    assert_eq!(kinds(&events), ["process_error"]);
    assert_eq!(
        events[0].data["error_class"],
        super::AGY_INVALID_MODEL_SELECTION
    );
    assert_eq!(
        format!("provider_error:{}", super::AGY_INVALID_MODEL_SELECTION),
        rsid_store::store_support::provider_defaults::AGY_INVALID_MODEL_SELECTION_STOP_REASON
    );
}

#[test]
fn result_without_usage_keeps_token_counts_unknown() {
    let events =
        decode_all(r#"{"event":"result","result":{"status":"SUCCESS","response":"done"}}"#);
    let usage = crate::monitor::extract_token_usage(&events[0]).unwrap();
    assert!(!usage.reported.prompt);
    assert!(!usage.reported.output);
    assert!(!usage.reported.cache_read);
}
