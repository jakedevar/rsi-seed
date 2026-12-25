//! Acceptance table for #5993: per-stream accumulators are linear in the number
//! of distinct reasoning indices and Responses calls, and one stream's aggregate
//! output is bounded by a typed, fixed-vocabulary refusal. The numeric limits
//! are literal here so an accidental cap increase cannot pass.
#![allow(clippy::unwrap_used)]

use base64::Engine as _;
use futures::stream;
use rsid_harness::{
    StreamBudget,
    bedrock_stream::read_bedrock_anthropic_stream_with_budget,
    errors::{ProviderError, ProviderErrorClass},
    providers::openai_responses::{ResponsesError, read_response_stream_with_budget},
    sse::{read_anthropic_sse_stream_with_budget, read_openai_sse_stream_with_budget},
};
use serde_json::json;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A budget far above any test stream, so only the algorithm is measured.
fn roomy() -> StreamBudget {
    StreamBudget::for_max_output_tokens(Some(50_000_000))
}

fn fixed_error(error: &ProviderError) -> bool {
    error.class == ProviderErrorClass::BadRequest
        && !error.retryable()
        && error.detail_code == "stream_request_rejected"
        && error.http_status.is_none()
        && error.error_type.is_none()
        && error.safe_phrase.is_none()
}

fn chunks(wire: Vec<u8>) -> impl futures::Stream<Item = Result<Vec<u8>, ()>> {
    // Transport chunks are independent of record boundaries.
    stream::iter(
        wire.chunks(64 * 1024)
            .map(|chunk| Ok::<_, ()>(chunk.to_vec()))
            .collect::<Vec<_>>(),
    )
}

async fn chat(
    wire: Vec<u8>,
    budget: StreamBudget,
) -> Result<rsid_harness::sse::OpenAiStreamResult, ProviderError> {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    read_openai_sse_stream_with_budget(chunks(wire), &tx, &CancellationToken::new(), budget).await
}

async fn anthropic(
    wire: Vec<u8>,
    budget: StreamBudget,
) -> Result<rsid_harness::sse::AnthropicStreamResult, ProviderError> {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    read_anthropic_sse_stream_with_budget(chunks(wire), &tx, &CancellationToken::new(), budget)
        .await
}

async fn bedrock(
    wire: Vec<u8>,
    budget: StreamBudget,
) -> Result<rsid_harness::sse::AnthropicStreamResult, ProviderError> {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    read_bedrock_anthropic_stream_with_budget(chunks(wire), &tx, &CancellationToken::new(), budget)
        .await
}

async fn responses(
    wire: Vec<u8>,
    budget: StreamBudget,
) -> Result<rsid_harness::types::ChatResponse, ProviderError> {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    match read_response_stream_with_budget(chunks(wire), &tx, &CancellationToken::new(), budget)
        .await
    {
        Ok(result) => Ok(result),
        Err(ResponsesError::Provider(error)) => Err(error),
        Err(ResponsesError::Process(error)) => panic!("expected typed provider error: {error}"),
    }
}

fn chat_delta(delta: serde_json::Value) -> String {
    format!("data: {}\n\n", json!({"choices":[{"delta":delta}]}))
}

fn anthropic_event(name: &str, data: serde_json::Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn bedrock_frame(event: serde_json::Value) -> Vec<u8> {
    let payload =
        json!({"bytes": base64::engine::general_purpose::STANDARD.encode(event.to_string())})
            .to_string();
    let mut headers = Vec::new();
    for (name, value) in [(":message-type", "event"), (":event-type", "chunk")] {
        headers.push(name.len() as u8);
        headers.extend_from_slice(name.as_bytes());
        headers.push(7);
        headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
        headers.extend_from_slice(value.as_bytes());
    }
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
    bytes.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend(headers);
    bytes.extend_from_slice(payload.as_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes
}

fn responses_event(value: serde_json::Value) -> String {
    format!("data: {value}\n\n")
}

fn large_tool_arguments() -> String {
    json!({"text": "abcd\"\\\nxyz".repeat(4096)}).to_string()
}

#[tokio::test]
async fn anthropic_stream_decodes_a_large_string_argument_exactly() {
    let arguments = large_tool_arguments();
    let mut wire = anthropic_event(
        "content_block_start",
        json!({"index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"echo","input":{}}}),
    );
    for chunk in arguments.as_bytes().chunks(173) {
        wire.push_str(&anthropic_event(
            "content_block_delta",
            json!({"index":0,"delta":{"type":"input_json_delta","partial_json":std::str::from_utf8(chunk).unwrap()}}),
        ));
    }
    wire.push_str(&anthropic_event("content_block_stop", json!({"index":0})));
    wire.push_str(&anthropic_event(
        "message_delta",
        json!({"delta":{"stop_reason":"tool_use"}}),
    ));
    wire.push_str(&anthropic_event("message_stop", json!({})));

    let (_, calls, _, stop_reason, _) = anthropic(
        wire.into_bytes(),
        StreamBudget::for_max_output_tokens(Some(8192)),
    )
    .await
    .unwrap();
    assert_eq!(stop_reason.as_deref(), Some("tool_use"));
    assert_eq!(calls.len(), 1);
    assert!(calls[0].arguments == arguments);
}

#[tokio::test]
async fn chat_stream_decodes_a_large_string_argument_exactly() {
    let arguments = large_tool_arguments();
    let mut wire = chat_delta(json!({
        "tool_calls":[{"index":0,"id":"call_1","function":{"name":"echo","arguments":""}}]
    }));
    for chunk in arguments.as_bytes().chunks(173) {
        wire.push_str(&chat_delta(json!({
            "tool_calls":[{"index":0,"function":{"arguments":std::str::from_utf8(chunk).unwrap()}}]
        })));
    }
    wire.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
    wire.push_str("data: [DONE]\n\n");

    let result = chat(
        wire.into_bytes(),
        StreamBudget::for_max_output_tokens(Some(8192)),
    )
    .await
    .unwrap();
    assert_eq!(result.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(result.tool_calls.len(), 1);
    assert!(result.tool_calls[0].arguments == arguments);
}

fn responses_tool_stream(arguments: &str, completed: bool) -> Vec<u8> {
    let mut wire = responses_event(json!({
        "type":"response.output_item.added","output_index":0,
        "item":{"type":"function_call","id":"item_1","call_id":"call_1","name":"echo",
                "status":"in_progress","arguments":""},
    }));
    for chunk in arguments.as_bytes().chunks(173) {
        wire.push_str(&responses_event(json!({
            "type":"response.function_call_arguments.delta","output_index":0,"item_id":"item_1",
            "delta":std::str::from_utf8(chunk).unwrap(),
        })));
    }
    let status = if completed { "completed" } else { "incomplete" };
    let item = json!({
        "type":"function_call","id":"item_1","call_id":"call_1","name":"echo",
        "status":status,"arguments":arguments,
    });
    wire.push_str(&responses_event(json!({
        "type":"response.output_item.done","output_index":0,"item":item,
    })));
    let response = if completed {
        json!({"status":status,"output":[]})
    } else {
        json!({"status":status,"incomplete_details":{"reason":"max_output_tokens"},"output":[item]})
    };
    wire.push_str(&responses_event(json!({
        "type":format!("response.{status}"),"response":response,
    })));
    wire.into_bytes()
}

#[tokio::test]
async fn responses_stream_decodes_a_large_string_argument_exactly() {
    let arguments = large_tool_arguments();
    let result = responses(
        responses_tool_stream(&arguments, true),
        StreamBudget::for_max_output_tokens(Some(8192)),
    )
    .await
    .unwrap();
    assert_eq!(result.tool_calls.len(), 1);
    assert!(result.tool_calls[0].arguments == arguments);
}

#[tokio::test]
async fn responses_stream_classifies_a_tool_call_cut_at_the_output_limit() {
    let error = responses(
        responses_tool_stream(r#"{"text":"cut"#, false),
        StreamBudget::for_max_output_tokens(Some(8192)),
    )
    .await
    .unwrap_err();
    assert_eq!(error.detail_code, "tool_call_output_cut");
    assert!(!error.retryable());
}

#[tokio::test]
async fn responses_stream_classifies_a_cut_before_the_function_item_is_finalized() {
    let wire = [
        responses_event(json!({
            "type":"response.function_call_arguments.delta","output_index":0,
            "item_id":"item_1","delta":"{\"text\":",
        })),
        responses_event(json!({
            "type":"response.incomplete",
            "response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]},
        })),
    ]
    .concat();
    let error = responses(wire.into_bytes(), roomy()).await.unwrap_err();
    assert_eq!(error.detail_code, "tool_call_output_cut");
}

/// Chat wire carrying `count` distinct-index reasoning blocks, batched so each
/// SSE line stays well under the 1 MiB Chat bound.
fn reasoning_wire(count: usize) -> Vec<u8> {
    let mut wire = String::new();
    for start in (0..count).step_by(5_000) {
        let blocks: Vec<_> = (start..(start + 5_000).min(count))
            .map(|index| json!({"index": index}))
            .collect();
        wire.push_str(&chat_delta(json!({"reasoning_details": blocks})));
    }
    wire.push_str("data: [DONE]\n\n");
    wire.into_bytes()
}

fn responses_wire(count: usize) -> Vec<u8> {
    let mut wire = String::new();
    for index in 0..count {
        wire.push_str(&responses_event(json!({
            "type": "response.output_item.done",
            "item": {"type":"function_call","call_id":format!("call_{index}"),"name":"t","arguments":"{}"},
        })));
        if index % 2 == 0 {
            // A repeated id must still dedupe to one call.
            wire.push_str(&responses_event(json!({
                "type": "response.output_item.done",
                "item": {"type":"function_call","call_id":format!("call_{index}"),"name":"t","arguments":"{}"},
            })));
        }
    }
    wire.push_str(&responses_event(
        json!({"type":"response.completed","response":{}}),
    ));
    wire.into_bytes()
}

/// Smallest of three timings, so one scheduler hiccup cannot fake growth.
async fn best_of_three<F, Fut>(mut run: F) -> Duration
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut best = Duration::MAX;
    for _ in 0..3 {
        let started = Instant::now();
        run().await;
        best = best.min(started.elapsed());
    }
    best
}

/// Linear work grows ~4x for 4x input; the quadratic scans grew >9x already at
/// 4x (#5993 probe) and ~16x in the limit. 8x separates them with margin.
const MAX_GROWTH_FOR_4X: f64 = 8.0;
const SMALL: usize = 40_000;

#[tokio::test]
async fn many_distinct_reasoning_indices_are_linear_and_merge_by_index() {
    let small_wire = reasoning_wire(SMALL);
    let large_wire = reasoning_wire(SMALL * 4);
    // Correctness first: every distinct index is one block.
    let result = chat(small_wire.clone(), roomy()).await.unwrap();
    let blocks = result.reasoning_details.unwrap();
    assert_eq!(blocks.len(), SMALL);
    assert_eq!(blocks[SMALL - 1]["index"], SMALL - 1);

    let small = best_of_three(|| async {
        chat(small_wire.clone(), roomy()).await.unwrap();
    })
    .await;
    let large = best_of_three(|| async {
        chat(large_wire.clone(), roomy()).await.unwrap();
    })
    .await;
    let growth = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(
        growth < MAX_GROWTH_FOR_4X,
        "reasoning merge is superlinear: {small:?} -> {large:?} (x{growth:.1} for 4x blocks)"
    );
}

#[tokio::test]
async fn same_index_deltas_still_continue_their_block() {
    let wire = [
        chat_delta(json!({"reasoning_details":[{"type":"reasoning.text","index":3,"text":"let "}]})),
        chat_delta(json!({"reasoning_details":[{"index":9,"text":"other"},{"index":3,"text":"me","signature":"s"}]})),
        chat_delta(json!({"reasoning_details":[{"type":"reasoning.summary"}]})),
        chat_delta(json!({"reasoning_details":[{"type":"reasoning.summary"}]})),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let blocks = chat(wire.into_bytes(), roomy())
        .await
        .unwrap()
        .reasoning_details
        .unwrap();
    assert_eq!(
        blocks,
        vec![
            json!({"type":"reasoning.text","index":3,"text":"let me","signature":"s"}),
            json!({"index":9,"text":"other"}),
            json!({"type":"reasoning.summary"}),
            json!({"type":"reasoning.summary"}),
        ]
    );
}

#[tokio::test]
async fn many_distinct_responses_calls_are_linear_and_dedupe_by_id() {
    let small_wire = responses_wire(SMALL);
    let large_wire = responses_wire(SMALL * 4);
    let result = responses(small_wire.clone(), roomy()).await.unwrap();
    assert_eq!(result.tool_calls.len(), SMALL);
    assert_eq!(
        result.tool_calls[SMALL - 1].id,
        format!("call_{}", SMALL - 1)
    );

    let small = best_of_three(|| async {
        responses(small_wire.clone(), roomy()).await.unwrap();
    })
    .await;
    let large = best_of_three(|| async {
        responses(large_wire.clone(), roomy()).await.unwrap();
    })
    .await;
    let growth = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(
        growth < MAX_GROWTH_FOR_4X,
        "Responses call dedupe is superlinear: {small:?} -> {large:?} (x{growth:.1} for 4x calls)"
    );
}

/// A valid stream of small records that never stops. `budget` is derived from a
/// one-token request: 16 bytes plus 8 MiB of slack.
const KIB: usize = 1024;
const FLOOD_RECORDS: usize = 12_000; // 12 MiB of 1 KiB deltas

fn one_token_budget() -> StreamBudget {
    StreamBudget::for_max_output_tokens(Some(1))
}

fn flood_wire(kind: &str, records: usize) -> Vec<u8> {
    let text = "x".repeat(KIB);
    let mut wire = Vec::new();
    match kind {
        "chat_content" => {
            for _ in 0..records {
                wire.extend(chat_delta(json!({"content": text})).into_bytes());
            }
            wire.extend(b"data: [DONE]\n\n");
        }
        "chat_reasoning" => {
            for _ in 0..records {
                wire.extend(chat_delta(json!({"reasoning": text})).into_bytes());
            }
            wire.extend(b"data: [DONE]\n\n");
        }
        "chat_reasoning_details_text" => {
            wire.extend(
                chat_delta(json!({"reasoning_details":[{"index":0,"text":""}]})).into_bytes(),
            );
            for _ in 0..records {
                wire.extend(
                    chat_delta(json!({"reasoning_details":[{"index":0,"text":text}]})).into_bytes(),
                );
            }
            wire.extend(b"data: [DONE]\n\n");
        }
        "chat_reasoning_details_blocks" => {
            for index in 0..records * 10 {
                wire.extend(
                    chat_delta(json!({"reasoning_details":[{"index":index}]})).into_bytes(),
                );
            }
            wire.extend(b"data: [DONE]\n\n");
        }
        "chat_tool_arguments" => {
            for _ in 0..records {
                wire.extend(
                    chat_delta(json!({"tool_calls":[{"index":0,"function":{"arguments":text}}]}))
                        .into_bytes(),
                );
            }
            wire.extend(b"data: [DONE]\n\n");
        }
        "anthropic_text" => {
            for _ in 0..records {
                wire.extend(
                    anthropic_event(
                        "content_block_delta",
                        json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}}),
                    )
                    .into_bytes(),
                );
            }
            wire.extend(
                anthropic_event("message_stop", json!({"type":"message_stop"})).into_bytes(),
            );
        }
        "anthropic_tool_arguments" => {
            wire.extend(
                anthropic_event(
                    "content_block_start",
                    json!({"type":"content_block_start","content_block":{"type":"tool_use","id":"t","name":"n","input":{}}}),
                )
                .into_bytes(),
            );
            for _ in 0..records {
                wire.extend(
                    anthropic_event(
                        "content_block_delta",
                        json!({"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":text}}),
                    )
                    .into_bytes(),
                );
            }
            wire.extend(
                anthropic_event("message_stop", json!({"type":"message_stop"})).into_bytes(),
            );
        }
        "anthropic_empty_tool_calls" => {
            for index in 0..records * 10 {
                wire.extend(
                    anthropic_event(
                        "content_block_start",
                        json!({"type":"content_block_start","content_block":{"type":"tool_use","id":format!("t{index}"),"name":"n","input":{}}}),
                    )
                    .into_bytes(),
                );
            }
            wire.extend(
                anthropic_event("message_stop", json!({"type":"message_stop"})).into_bytes(),
            );
        }
        "bedrock_text" => {
            for _ in 0..records {
                wire.extend(bedrock_frame(
                    json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}}),
                ));
            }
            wire.extend(bedrock_frame(json!({"type":"message_stop"})));
        }
        "responses_text" => {
            for _ in 0..records {
                wire.extend(
                    responses_event(json!({"type":"response.output_text.delta","delta":text}))
                        .into_bytes(),
                );
            }
            wire.extend(
                responses_event(json!({"type":"response.completed","response":{}})).into_bytes(),
            );
        }
        "responses_calls" => {
            for index in 0..records * 10 {
                wire.extend(
                    responses_event(json!({
                        "type":"response.output_item.done",
                        "item":{"type":"function_call","call_id":format!("c{index}"),"name":"n","arguments":"{}"},
                    }))
                    .into_bytes(),
                );
            }
            wire.extend(
                responses_event(json!({"type":"response.completed","response":{}})).into_bytes(),
            );
        }
        other => panic!("unknown flood {other}"),
    }
    wire
}

async fn run(kind: &str, wire: Vec<u8>, budget: StreamBudget) -> Result<(), ProviderError> {
    match kind {
        k if k.starts_with("chat_") => chat(wire, budget).await.map(|_| ()),
        k if k.starts_with("anthropic_") => anthropic(wire, budget).await.map(|_| ()),
        k if k.starts_with("bedrock_") => bedrock(wire, budget).await.map(|_| ()),
        k if k.starts_with("responses_") => responses(wire, budget).await.map(|_| ()),
        other => panic!("unknown reader {other}"),
    }
}

const FLOODS: &[&str] = &[
    "chat_content",
    "chat_reasoning",
    "chat_reasoning_details_text",
    "chat_reasoning_details_blocks",
    "chat_tool_arguments",
    "anthropic_text",
    "anthropic_tool_arguments",
    "anthropic_empty_tool_calls",
    "bedrock_text",
    "responses_text",
    "responses_calls",
];

#[tokio::test]
async fn over_cap_aggregate_stream_is_refused_with_the_fixed_code() {
    for kind in FLOODS {
        let error = run(kind, flood_wire(kind, FLOOD_RECORDS), one_token_budget())
            .await
            .expect_err(kind);
        assert!(fixed_error(&error), "{kind}: {error:?}");
    }
}

#[tokio::test]
async fn the_same_streams_complete_under_a_budget_that_fits_them() {
    // 12 MiB of output needs 750k tokens at 16 bytes; 8 MiB of slack is added.
    for kind in FLOODS {
        let budget = StreamBudget::for_max_output_tokens(Some(2_000_000));
        run(kind, flood_wire(kind, FLOOD_RECORDS), budget)
            .await
            .unwrap_or_else(|error| panic!("{kind}: {error:?}"));
    }
}

#[tokio::test]
async fn an_honest_stream_within_its_max_output_tokens_is_accepted() {
    // 1000 tokens allow 16_000 + 8 MiB bytes; an honest 4-byte-per-token stream
    // is 4000 bytes.
    let budget = StreamBudget::for_max_output_tokens(Some(1000));
    let wire = flood_wire("chat_content", 4);
    let result = chat(wire, budget).await.unwrap();
    assert_eq!(result.content.len(), 4 * KIB);
}

#[tokio::test]
async fn the_unbudgeted_readers_still_cap_a_runaway_stream() {
    // The defaults keep today's call sites bounded: 32 MiB of small records.
    let wire = flood_wire("chat_content", 33 * 1024);
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let error =
        rsid_harness::sse::read_openai_sse_stream(chunks(wire), &tx, &CancellationToken::new())
            .await
            .unwrap_err();
    assert!(fixed_error(&error), "{error:?}");
}
