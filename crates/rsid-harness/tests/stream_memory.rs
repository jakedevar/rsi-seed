//! #5997: one Anthropic SSE record at the 256 MiB line bound must not hold many
//! copies of itself. Observed before the fix: 3x the line for a valid hosted
//! result (raw line, parsed Value, cloned block) and 11x for invalid UTF-8
//! (lossy decoding adds up to 3x the line, again in the parsed Value).
//!
//! The binary installs a counting allocator, so it holds exactly one test:
//! another test thread would add its own allocations to the measured peak.
//! The limits are literal so an accidental cap increase cannot pass.

#![allow(clippy::unwrap_used)] // Measurement fixture.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use futures::stream;
use rsid_harness::errors::ProviderErrorClass;
use rsid_harness::sse::read_anthropic_sse_stream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const ANTHROPIC_LINE: usize = 256 * 1024 * 1024;
/// Parser and bookkeeping headroom beyond two copies of the line.
const SLACK: usize = 4 * 1024 * 1024;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(by: usize) {
    let live = LIVE.fetch_add(by, Relaxed) + by;
    PEAK.fetch_max(live, Relaxed);
}

// SAFETY: every call forwards to the system allocator with the caller's layout;
// the counters only observe sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grow(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Relaxed);
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            grow(layout.size());
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if !moved.is_null() {
            if new_size >= layout.size() {
                grow(new_size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A wire whose data line is exactly `ANTHROPIC_LINE` bytes (excluding LF) and
/// holds a valid hosted web_fetch result; returns it and the payload offset.
fn exact_bound_wire() -> (Vec<u8>, usize) {
    let head = "event: content_block_start\n";
    let prefix = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"web_fetch_tool_result","tool_use_id":"fetch_1","content":""#;
    let suffix = r#""}}"#;
    let payload = ANTHROPIC_LINE - prefix.len() - suffix.len();
    let mut wire = Vec::with_capacity(head.len() + ANTHROPIC_LINE + 64);
    wire.extend_from_slice(head.as_bytes());
    wire.extend_from_slice(prefix.as_bytes());
    let at = wire.len();
    wire.resize(at + payload, b'A');
    wire.extend_from_slice(suffix.as_bytes());
    wire.extend_from_slice(b"\n\n");
    wire.extend_from_slice(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
    (wire, at)
}

async fn read(
    wire: &[u8],
) -> Result<rsid_harness::sse::AnthropicStreamResult, rsid_harness::errors::ProviderError> {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    read_anthropic_sse_stream(
        stream::iter(wire.chunks(64 * 1024).map(Ok::<_, ()>)),
        &tx,
        &CancellationToken::new(),
    )
    .await
}

/// Peak heap above what was live before the read.
fn reset_peak() -> usize {
    let live = LIVE.load(Relaxed);
    PEAK.store(live, Relaxed);
    live
}

#[tokio::test]
async fn exact_bound_hosted_record_peaks_at_two_copies() {
    let (mut wire, at) = exact_bound_wire();
    assert_eq!(
        wire.iter().position(|b| *b == b'\n').map(|first| {
            let rest = &wire[first + 1..];
            rest.iter().position(|b| *b == b'\n').unwrap()
        }),
        Some(ANTHROPIC_LINE)
    );

    // Valid record: raw line plus the parsed Value, the block moved not cloned.
    let base = reset_peak();
    let result = read(&wire).await.unwrap();
    let peak = PEAK.load(Relaxed) - base;
    assert_eq!(result.1.len(), 1);
    assert!(result.1[0].hosted && result.1[0].is_result);
    let content = result.1[0].hosted_result.as_ref().unwrap()["content"]
        .as_str()
        .unwrap()
        .len();
    assert!(content > ANTHROPIC_LINE - 1024);
    drop(result);
    assert!(
        peak <= 2 * ANTHROPIC_LINE + SLACK,
        "valid exact-bound record peaked at {peak} bytes ({:.2}x the line)",
        peak as f64 / ANTHROPIC_LINE as f64
    );

    // Invalid UTF-8 inside the string: strict decoding refuses it without a
    // lossy copy, with the existing closed size-refusal vocabulary.
    wire[at + 1024] = 0xFF;
    let base = reset_peak();
    let error = read(&wire).await.unwrap_err();
    let peak = PEAK.load(Relaxed) - base;
    assert_eq!(error.class, ProviderErrorClass::BadRequest);
    assert_eq!(error.detail_code, "stream_request_rejected");
    assert!(
        peak <= 2 * ANTHROPIC_LINE + SLACK,
        "invalid exact-bound record peaked at {peak} bytes ({:.2}x the line)",
        peak as f64 / ANTHROPIC_LINE as f64
    );
}
