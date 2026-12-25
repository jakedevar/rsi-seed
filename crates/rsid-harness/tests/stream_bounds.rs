//! Independent acceptance table for #5975 slice 3. Keep the limits literal here:
//! importing implementation constants would let an accidental cap increase pass.
#![allow(clippy::unwrap_used)]

use base64::Engine as _;
use futures::{StreamExt, stream};
use rsid_harness::{
    bedrock_stream::read_bedrock_anthropic_stream,
    errors::{ProviderError, ProviderErrorClass},
    providers::openai_responses::{ResponsesError, read_response_stream, response_error},
    sse::{read_anthropic_sse_stream, read_openai_sse_stream, stream_error_event},
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const LINE: usize = 1024 * 1024;
const ANTHROPIC_LINE: usize = 256 * 1024 * 1024;
const EVENT: usize = 16 * 1024 * 1024;
const FRAME: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
enum Reader {
    Chat,
    Anthropic,
    Bedrock,
    Responses,
}

fn line_bound(reader: Reader) -> usize {
    match reader {
        Reader::Chat => LINE,
        Reader::Anthropic => ANTHROPIC_LINE,
        Reader::Responses => EVENT,
        Reader::Bedrock => panic!("Bedrock uses frames"),
    }
}

async fn read<I, B>(reader: Reader, bytes: I) -> Result<String, ProviderError>
where
    I: IntoIterator<Item = B>,
    B: AsRef<[u8]>,
{
    let stream = stream::iter(bytes.into_iter().map(Ok::<_, ()>));
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let cancel = CancellationToken::new();
    match reader {
        Reader::Chat => read_openai_sse_stream(stream, &tx, &cancel)
            .await
            .map(|result| result.content),
        Reader::Anthropic => read_anthropic_sse_stream(stream, &tx, &cancel)
            .await
            .map(|result| result.0),
        Reader::Bedrock => read_bedrock_anthropic_stream(stream, &tx, &cancel)
            .await
            .map(|result| result.0),
        Reader::Responses => match read_response_stream(stream, &tx, &cancel).await {
            Ok(result) => Ok(result.content),
            Err(ResponsesError::Provider(error)) => Err(error),
            Err(ResponsesError::Process(error)) => panic!("expected typed provider error: {error}"),
        },
    }
}

fn frame(payload: &[u8]) -> Vec<u8> {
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
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(&[0; 4]);
    bytes
}

fn bedrock_event(event: serde_json::Value) -> Vec<u8> {
    frame(
        json!({"bytes": base64::engine::general_purpose::STANDARD.encode(event.to_string())})
            .to_string()
            .as_bytes(),
    )
}

fn finished(reader: Reader) -> Vec<u8> {
    match reader {
        Reader::Chat => b"data: [DONE]\n\n".to_vec(),
        Reader::Anthropic => b"event: message_stop\ndata: {}\n\n".to_vec(),
        Reader::Responses => {
            b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n".to_vec()
        }
        Reader::Bedrock => bedrock_event(json!({"type":"message_stop"})),
    }
}

fn fixed_error(error: &ProviderError) -> bool {
    error.class == ProviderErrorClass::BadRequest
        && !error.retryable()
        && error.detail_code == "stream_request_rejected"
        && error.http_status.is_none()
        && error.error_type.is_none()
        && error.safe_phrase.is_none()
        && serde_json::to_value(error).unwrap()["detail_code"] == "stream_request_rejected"
}

#[tokio::test]
async fn streaming_reader_adversarial_table() {
    let mut failures = Vec::new();
    for reader in [Reader::Chat, Reader::Anthropic, Reader::Responses] {
        let line = line_bound(reader);
        for (name, size, fragmented) in [
            ("one byte over line bound", line + 1, false),
            ("huge line without newline", line + 8 * LINE, false),
            ("fragmented line without newline", line + 1, true),
        ] {
            let result = if fragmented {
                // Reuse a small transport chunk instead of allocating another
                // full Anthropic record alongside the reader's carry buffer.
                let chunk = [b'x'; 4096];
                read(
                    reader,
                    std::iter::repeat_n(chunk.as_slice(), line / 4096)
                        .chain(std::iter::once(&b"x"[..])),
                )
                .await
            } else {
                read(reader, [vec![b'x'; size]]).await
            };
            if !result.as_ref().is_err_and(fixed_error) {
                failures.push(format!("{reader:?}: {name}: {result:?}"));
            }
        }

        // The cap is on records, not the transport chunk. A large chunk made
        // of legal lines must still work; an exactly-at-cap comment is legal.
        let mut input = Vec::with_capacity(line + 4 * (LINE + 1) + 128);
        input.resize(line, b':');
        input.push(b'\n');
        for _ in 0..4 {
            input.extend(vec![b':'; LINE]);
            input.push(b'\n');
        }
        input.extend(finished(reader));
        if read(reader, vec![input]).await.as_deref() != Ok("") {
            failures.push(format!("{reader:?}: legal coalesced lines"));
        }
    }

    // Every individual data line is small. Only the aggregate event crosses
    // the bound, without an empty line ever allowing a parse/reset.
    let mut event = b"data: ".to_vec();
    event.extend(vec![b'x'; LINE - 6]);
    event.push(b'\n');
    let mut chunks = vec![event; EVENT / (LINE - 6)];
    let remaining = EVENT - (LINE - 6) * chunks.len();
    chunks.push(format!("data: {}\n", "x".repeat(remaining + 1)).into_bytes());
    let result = read(Reader::Responses, chunks).await;
    if !result.as_ref().is_err_and(fixed_error) {
        failures.push(format!("Responses: aggregate event_data: {result:?}"));
    }

    for (name, bytes) in [
        ("giant length prefix alone", u32::MAX.to_be_bytes().to_vec()),
        (
            "frame bound plus one",
            ((FRAME + 1) as u32).to_be_bytes().to_vec(),
        ),
        ("oversized payload in one chunk", frame(&vec![b'x'; FRAME])),
        (
            "oversized headers prefix",
            [
                (FRAME as u32).to_be_bytes(),
                (128 * 1024 + 1u32).to_be_bytes(),
            ]
            .concat(),
        ),
    ] {
        let result = read(Reader::Bedrock, vec![bytes]).await;
        if !result.as_ref().is_err_and(fixed_error) {
            failures.push(format!("Bedrock: {name}: {result:?}"));
        }
    }

    // Exercise the public classifier too: no caller may serialize/lowercase
    // an unbounded Value, including the numeric-code branch (#5987 finding 4).
    for field in ["message", "type", "code", "unknown"] {
        let mut error = json!({"code":503});
        error[field] = json!("x".repeat(LINE + 1));
        let result = stream_error_event(&error);
        if !fixed_error(&result) {
            failures.push(format!(
                "numeric/string error classifier: {field}: {result:?}"
            ));
        }
    }
    let result = response_error(&json!({"error":{"status":503,"message":"x".repeat(EVENT + 1)}}));
    if !fixed_error(&result) {
        failures.push(format!("Responses direct classifier: {result:?}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn hosted_pdf_event_is_accepted_in_transport_chunks() {
    // Hosted web_fetch returns the whole document on one content_block_start
    // line. A 900 KB PDF yields 1.2 MB of base64, above the old shared cap.
    let pdf = base64::engine::general_purpose::STANDARD.encode(vec![b'p'; 900_000]);
    let block = json!({
        "type":"web_fetch_tool_result", "tool_use_id":"fetch_1",
        "content": {"type":"web_fetch_result", "url":"https://example.com/paper.pdf",
            "content":{"type":"document", "source":{
                "type":"base64", "media_type":"application/pdf", "data":pdf
            }}}
    });
    let mut wire = format!(
        "event: content_block_start\ndata: {}\n\n",
        json!({
            "type":"content_block_start", "index":0, "content_block":block
        })
    )
    .into_bytes();
    wire.extend(finished(Reader::Anthropic));
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let result = read_anthropic_sse_stream(
        stream::iter(wire.chunks(16 * 1024).map(Ok::<_, ()>)),
        &tx,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.1.len(), 1);
    assert!(result.1[0].hosted && result.1[0].is_result);
    assert_eq!(result.1[0].hosted_result.as_ref(), Some(&block));
}

#[tokio::test]
async fn single_line_completed_events_are_accepted() {
    // Exercise both the review's 1.5 MiB regression and the new raw-line
    // boundary, including the data prefix but excluding LF.
    for line in [LINE + LINE / 2, EVENT] {
        let expected = "r".repeat(line - b"data: ".len() - br#"{"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":""}]}]}}"#.len());
        let wire = format!(
            "data: {}\n\n",
            json!({
                "type":"response.completed", "response":{"output":[{
                    "type":"message", "content":[{"type":"output_text", "text":expected}]
                }]}
            })
        )
        .into_bytes();
        assert_eq!(wire.len(), line + 2);
        assert_eq!(
            read(Reader::Responses, wire.chunks(16 * 1024))
                .await
                .unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn wire_usage_counters_remain_representable() {
    use rsid_harness::{
        providers::openai_responses::usage,
        sse::{AnthropicStreamState, apply_chat_usage},
        types::TokenUsage,
    };
    let mut counters = TokenUsage::default();
    for _ in 0..2 {
        apply_chat_usage(
            &mut counters,
            &json!({"prompt_tokens":u64::MAX,"completion_tokens":u64::MAX}),
        );
    }
    assert_eq!(counters.total_tokens, u64::MAX);
    assert_eq!(
        usage(&json!({"input_tokens":u64::MAX,"output_tokens":1})).total_tokens,
        u64::MAX
    );
    let mut state = AnthropicStreamState::default();
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    state
        .apply(
            "message_start",
            &json!({"message":{"usage":{
                "input_tokens":u64::MAX,"cache_creation_input_tokens":1,"cache_read_input_tokens":1
            }}}),
            &tx,
        )
        .await
        .expect("message_start applies without touching the closed channel");
    state
        .apply("message_delta", &json!({"usage":{"output_tokens":1}}), &tx)
        .await
        .expect("message_delta applies");
    state
        .apply("message_stop", &json!({}), &tx)
        .await
        .expect("message_stop applies");
    assert_eq!(state.finish().unwrap().2.total_tokens, u64::MAX);
}

#[tokio::test]
async fn legal_boundary_records_and_sparse_index_table() {
    // Exactly 16 MiB of event data, followed by another event: acceptance and
    // reset are both required, independently of the per-line cap.
    let mut data = br#"{"type":"ignored","padding":""#.to_vec();
    data.resize(EVENT - 2, b'x');
    data.extend_from_slice(b"\"}");
    let mut wire = Vec::new();
    for part in data.chunks(LINE - 6) {
        wire.extend_from_slice(b"data: ");
        wire.extend_from_slice(part);
        wire.push(b'\n');
    }
    wire.push(b'\n');
    wire.extend(finished(Reader::Responses));
    assert_eq!(read(Reader::Responses, vec![wire]).await.unwrap(), "");

    // Coalesced frames whose combined transport chunk exceeds the frame cap
    // must be processed individually, including an exactly-at-cap frame.
    let payload = json!({"bytes":base64::engine::general_purpose::STANDARD.encode(
        json!({"type":"message_stop"}).to_string())})
    .to_string();
    let overhead = frame(b"").len();
    let mut padded = payload.into_bytes();
    padded.resize(FRAME - overhead, b' ');
    let mut wire = frame(&padded);
    assert_eq!(wire.len(), FRAME);
    wire.extend(finished(Reader::Bedrock));
    assert_eq!(read(Reader::Bedrock, vec![wire]).await.unwrap(), "");

    for index in [1024, u64::MAX] {
        let wire = format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"tool_calls":[{"index":index}]}}]})
        );
        let error = read(Reader::Chat, vec![wire.into_bytes()])
            .await
            .unwrap_err();
        assert!(fixed_error(&error));
    }
    let mut wire = format!(
        "data: {}\n\n",
        json!({"choices":[{"delta":{"tool_calls":[{"index":1023}]}}]})
    )
    .into_bytes();
    wire.extend(finished(Reader::Chat));
    assert_eq!(read(Reader::Chat, vec![wire]).await.unwrap(), "");
}

#[tokio::test]
async fn streaming_utf8_chunk_split_table() {
    for reader in [
        Reader::Chat,
        Reader::Anthropic,
        Reader::Bedrock,
        Reader::Responses,
    ] {
        for raw in [
            "aé€🦀z".as_bytes(),
            b"a\xf0\x9f\xff\xe2\x82\xacz",
            b"a\xe2z",
        ] {
            // Bedrock JSON is strict UTF-8; lossy replacement is the SSE
            // readers' existing behavior, not a change to binary frames.
            if matches!(reader, Reader::Bedrock) && std::str::from_utf8(raw).is_err() {
                continue;
            }
            let expected = String::from_utf8_lossy(raw);
            let (prefix, suffix): (&[u8], &[u8]) = match reader {
                Reader::Chat => (b"data: {\"choices\":[{\"delta\":{\"content\":\"", b"\"}}]}\n\n"),
                Reader::Anthropic => (b"event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"", b"\"}}\n\n"),
                Reader::Responses => (b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"", b"\"}\n\n"),
                Reader::Bedrock => (b"{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"", b"\"}}"),
            };
            let mut wire = [prefix, raw, suffix].concat();
            if matches!(reader, Reader::Bedrock) {
                wire = frame(
                    json!({"bytes":base64::engine::general_purpose::STANDARD.encode(wire)})
                        .to_string()
                        .as_bytes(),
                );
            }
            wire.extend(finished(reader));
            // Every cut, and one byte per chunk, must preserve valid UTF-8
            // and match whole-input lossy decoding for genuinely invalid bytes.
            for cut in 0..=wire.len() {
                let actual = read(reader, vec![wire[..cut].to_vec(), wire[cut..].to_vec()])
                    .await
                    .unwrap();
                assert_eq!(actual, expected, "{reader:?}, cut {cut}");
            }
            let actual = read(reader, wire.chunks(1)).await.unwrap();
            assert_eq!(actual, expected, "{reader:?}, bytewise");
        }
    }
}

#[tokio::test]
async fn rejected_prefix_does_not_poll_the_next_chunk() {
    for reader in [
        Reader::Chat,
        Reader::Anthropic,
        Reader::Bedrock,
        Reader::Responses,
    ] {
        let first = if matches!(reader, Reader::Bedrock) {
            u32::MAX.to_be_bytes().to_vec()
        } else {
            vec![b'x'; line_bound(reader) + 1]
        };
        let mut polls = 0;
        let input = stream::iter([Ok::<_, ()>(first), Ok(vec![0; 1])]).inspect(|_| polls += 1);
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let cancel = CancellationToken::new();
        match reader {
            Reader::Chat => {
                let _ = read_openai_sse_stream(input, &tx, &cancel).await;
            }
            Reader::Anthropic => {
                let _ = read_anthropic_sse_stream(input, &tx, &cancel).await;
            }
            Reader::Bedrock => {
                let _ = read_bedrock_anthropic_stream(input, &tx, &cancel).await;
            }
            Reader::Responses => {
                let _ = read_response_stream(input, &tx, &cancel).await;
            }
        }
        assert_eq!(
            polls, 1,
            "{reader:?} must decide at the first over-bound prefix"
        );
    }
}
