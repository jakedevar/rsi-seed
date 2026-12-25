//! Bounded reads of non-streaming provider HTTP bodies (#5994).
//!
//! A provider controls the body, so it is never read whole: the chunk loop
//! stops pulling the stream as soon as the cap is passed, and the buffer never
//! holds more than the cap (at most one chunk is inspected past it).

use crate::error::DaemonError;
use futures::{Stream, StreamExt};
use serde_json::Value;

/// Bytes of an HTTP error body kept for classification.
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Bytes accepted for a successful non-streaming response body.
pub const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;

/// The bounded prefix of a body and whether more bytes followed it.
#[derive(Debug, Default)]
pub struct CappedBody {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

/// Collect at most `cap` bytes; a read error ends the body where it stands.
pub async fn read_capped<S, B, E>(mut stream: S, cap: usize) -> CappedBody
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    let mut body = CappedBody::default();
    while let Some(Ok(chunk)) = stream.next().await {
        let chunk = chunk.as_ref();
        let room = cap - body.bytes.len();
        if chunk.len() > room {
            body.bytes.extend_from_slice(&chunk[..room]);
            body.truncated = true;
            break;
        }
        body.bytes.extend_from_slice(chunk);
    }
    body
}

/// The bounded prefix of an HTTP error body as text.
pub async fn error_body_text(response: reqwest::Response) -> String {
    let body = read_capped(response.bytes_stream(), MAX_ERROR_BODY_BYTES).await;
    String::from_utf8_lossy(&body.bytes).into_owned()
}

/// Parse a successful non-streaming JSON body, refusing one over the cap
/// without reading the rest of it. `label` names the provider in the error.
pub async fn read_json_bounded(
    response: reqwest::Response,
    label: &str,
) -> Result<Value, DaemonError> {
    if response
        .content_length()
        .is_some_and(|declared| declared > MAX_RESPONSE_BODY_BYTES as u64)
    {
        return Err(too_big(label));
    }
    let body = read_capped(response.bytes_stream(), MAX_RESPONSE_BODY_BYTES).await;
    if body.truncated {
        return Err(too_big(label));
    }
    serde_json::from_slice(&body.bytes)
        .map_err(|_| DaemonError::Process(format!("{label} parse error: invalid JSON body")))
}

fn too_big(label: &str) -> DaemonError {
    DaemonError::Process(format!(
        "{label} response body exceeds the {MAX_RESPONSE_BODY_BYTES} byte limit"
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use futures::stream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn stops_pulling_once_the_cap_is_passed() {
        let pulled = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&pulled);
        // An effectively endless body of 1 KiB chunks.
        let endless = stream::iter(0..usize::MAX).map(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ()>(vec![b'x'; 1024])
        });
        let body = read_capped(Box::pin(endless), 4096).await;
        assert_eq!(body.bytes.len(), 4096);
        assert!(body.truncated);
        // cap / chunk full chunks plus the one chunk that crossed it.
        assert_eq!(pulled.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn a_body_of_exactly_the_cap_is_not_truncated() {
        let chunks = stream::iter(vec![Ok::<_, ()>(vec![1u8; 8]), Ok(vec![2u8; 8])]);
        let body = read_capped(chunks, 16).await;
        assert_eq!(body.bytes.len(), 16);
        assert!(!body.truncated);
    }

    #[tokio::test]
    async fn a_read_error_keeps_the_prefix_read_so_far() {
        let chunks = stream::iter(vec![Ok(vec![7u8; 3]), Err(()), Ok(vec![9u8; 3])]);
        let body = read_capped(chunks, 16).await;
        assert_eq!(body.bytes, vec![7u8; 3]);
        assert!(!body.truncated);
    }
}
