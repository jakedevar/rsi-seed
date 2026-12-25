use rsi_common::types::ConversationEvent;
use std::sync::{Arc, Mutex};

/// Bytes of decoded cold transcripts kept in memory (plan §4.2).
pub const EVENT_CACHE_BUDGET: usize = 64 * 1024 * 1024;

struct CachedTranscript {
    session_id: String,
    sha256: String,
    bytes: usize,
    events: Arc<Vec<ConversationEvent>>,
}

struct EventCache {
    entries: std::collections::VecDeque<CachedTranscript>,
    bytes: usize,
}

static EVENT_CACHE: Mutex<EventCache> = Mutex::new(EventCache {
    entries: std::collections::VecDeque::new(),
    bytes: 0,
});

pub fn cache_lookup(session_id: &str, sha256: &str) -> Option<Arc<Vec<ConversationEvent>>> {
    let mut cache = EVENT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let at = cache
        .entries
        .iter()
        .position(|entry| entry.session_id == session_id && entry.sha256 == sha256)?;
    let entry = cache.entries.remove(at)?;
    let events = Arc::clone(&entry.events);
    cache.entries.push_back(entry);
    Some(events)
}

pub fn cache_insert(
    session_id: &str,
    sha256: &str,
    bytes: usize,
    events: &Arc<Vec<ConversationEvent>>,
) {
    if bytes > EVENT_CACHE_BUDGET {
        return;
    }
    let mut cache = EVENT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache
        .entries
        .retain(|entry| !(entry.session_id == session_id && entry.sha256 == sha256));
    cache.bytes = cache.entries.iter().map(|entry| entry.bytes).sum();
    while cache.bytes + bytes > EVENT_CACHE_BUDGET {
        let Some(old) = cache.entries.pop_front() else {
            break;
        };
        cache.bytes = cache.bytes.saturating_sub(old.bytes);
    }
    cache.bytes += bytes;
    cache.entries.push_back(CachedTranscript {
        session_id: session_id.to_string(),
        sha256: sha256.to_string(),
        bytes,
        events: Arc::clone(events),
    });
}

/// Drops every cached transcript of `session_id` (after a restore its rows are
/// live again).
pub fn cache_forget(session_id: &str) {
    let mut cache = EVENT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.entries.retain(|entry| entry.session_id != session_id);
    cache.bytes = cache.entries.iter().map(|entry| entry.bytes).sum();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_keys_transcripts_by_session_and_digest() {
        let session = "cache-key-test";
        let old = Arc::new(Vec::new());
        let current = Arc::new(Vec::new());
        cache_insert(session, "old", 1, &old);
        cache_insert(session, "current", 1, &current);
        assert!(Arc::ptr_eq(
            &cache_lookup(session, "current").unwrap(),
            &current
        ));
        assert!(Arc::ptr_eq(&cache_lookup(session, "old").unwrap(), &old));
        cache_forget(session);
        assert!(cache_lookup(session, "current").is_none());
        assert!(cache_lookup(session, "old").is_none());
    }
}
