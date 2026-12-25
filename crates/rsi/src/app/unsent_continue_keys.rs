//! #5801: the idempotency key of each `ContinueSession` whose outcome is
//! unknown, kept per session by the App so it outlives the client.
//!
//! A reconnect builds a new `DaemonClient` and installs it, so a key kept in
//! the client is lost exactly when the operator needs it. The App lives across
//! reconnects, so the keys live here. One entry per session, so a send to
//! another session never drops this session's key, and the whole store is
//! bounded: past [`MAX_KEPT`] the oldest entry goes, but only once a send's
//! outcome is actually unknown ([`UnsentContinueKeys::trim_to_bound`]). A key
//! is kept before its send goes out, so a send dropped mid-flight still has
//! it; that one in-flight entry may stand beside [`MAX_KEPT`] held keys until
//! the answer clears it, so a send that succeeds never evicts another
//! session's held key.
//!
//! The store holds the SHA-256 of each text, not the text, and with each key
//! the time after which the state file drops it: the App writes these entries
//! and those of the queued sends to that file, and reads them back at start
//! ([`kept_before_this_start`]). A key the App holds is used for as long as
//! the App runs, as before.

use crate::state::unconfirmed_sends::{self, SendWay, UnconfirmedSend};
use std::collections::{HashMap, VecDeque};
use uuid::Uuid;

/// How many sessions may hold a kept key at once. Each is one unanswered
/// send, so a handful is far more than an operator has in flight.
pub(crate) const MAX_KEPT: usize = 8;

// The state file takes the kept keys and the one in flight.
const _: () = assert!(MAX_KEPT + 1 == unconfirmed_sends::MAX_PER_WAY);

#[derive(Debug, Default)]
pub(crate) struct UnsentContinueKeys {
    /// Oldest first.
    entries: VecDeque<UnconfirmedSend>,
}

impl UnsentContinueKeys {
    /// The key to send this text under: the kept one when this session holds
    /// a key for exactly this text, otherwise `None` (the caller makes a new one).
    pub(crate) fn key_for(&self, session_id: Uuid, text: &str) -> Option<Uuid> {
        self.entries
            .iter()
            .find(|kept| kept.session_id == session_id && kept.text_sha256.is_of(text))
            .map(|kept| kept.idempotency_key)
    }

    /// A `ContinueSession` of exactly this text to this session was sent and
    /// its outcome is unknown, so its key is still kept: the retry must be a
    /// `ContinueSession` again, with that key.
    pub(crate) fn matches(&self, session_id: Uuid, text: &str) -> bool {
        self.key_for(session_id, text).is_some()
    }

    /// This session holds a kept key for a DIFFERENT text: an earlier send may
    /// have arrived, and a send of this text goes out under a new key.
    pub(crate) fn differs(&self, session_id: Uuid, text: &str) -> bool {
        self.entries
            .iter()
            .any(|kept| kept.session_id == session_id && !kept.text_sha256.is_of(text))
    }

    /// Keep `key` for this session's send of `text`, replacing whatever this
    /// session held. The send is in flight, so one entry past [`MAX_KEPT`] is
    /// allowed (a send that is answered clears it); the hard limit is
    /// [`MAX_KEPT`] plus that one, the oldest going first.
    pub(crate) fn keep(&mut self, session_id: Uuid, text: &str, key: Uuid) {
        self.clear(session_id);
        self.entries.push_back(UnconfirmedSend::new(
            session_id,
            text,
            key,
            SendWay::Continue,
            chrono::Utc::now(),
        ));
        while self.entries.len() > MAX_KEPT + 1 {
            self.entries.pop_front();
        }
    }

    /// A send's outcome is unknown and its key stays kept: now the store is
    /// held to [`MAX_KEPT`], the oldest entry going first.
    pub(crate) fn trim_to_bound(&mut self) {
        while self.entries.len() > MAX_KEPT {
            self.entries.pop_front();
        }
    }

    /// The daemon answered for this session (any answer, including
    /// `turn_attempt_uncertain`): nothing resends, so the key goes.
    pub(crate) fn clear(&mut self, session_id: Uuid) {
        self.entries.retain(|kept| kept.session_id != session_id);
    }

    /// Every kept entry, oldest first.
    pub(crate) fn kept(&self) -> impl Iterator<Item = &UnconfirmedSend> {
        self.entries.iter()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// The kept keys the state file holds at `now`, as the App holds them: the
/// continues, at most [`MAX_KEPT`] (none is in flight at a start, so the
/// outcome of each is unknown), and the queued sends by session. An entry
/// past its time is not among them.
pub(crate) fn kept_before_this_start(
    now: chrono::DateTime<chrono::Utc>,
) -> (UnsentContinueKeys, HashMap<Uuid, UnconfirmedSend>) {
    let mut continues = UnsentContinueKeys::default();
    let mut queued = HashMap::new();
    let mut read = unconfirmed_sends::load(now);
    read.sort_by_key(|send| send.expires_at);
    for send in read {
        match send.way {
            SendWay::Continue => {
                continues.clear(send.session_id);
                continues.entries.push_back(send);
            }
            SendWay::Queue => {
                queued.insert(send.session_id, send);
            }
        }
    }
    continues.trim_to_bound();
    (continues, queued)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_key_is_found_for_its_session_and_exact_text_only() {
        let mut keys = UnsentContinueKeys::default();
        let (session, other) = (Uuid::new_v4(), Uuid::new_v4());
        let key = Uuid::new_v4();
        keys.keep(session, "hello", key);
        assert_eq!(keys.key_for(session, "hello"), Some(key));
        assert!(keys.matches(session, "hello"));
        assert!(!keys.matches(session, "other"));
        assert!(!keys.matches(other, "hello"));
        assert!(keys.differs(session, "other"));
        assert!(!keys.differs(session, "hello"));
        assert!(!keys.differs(other, "other"));
    }

    #[test]
    fn another_text_replaces_the_key_of_that_session_only() {
        let mut keys = UnsentContinueKeys::default();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let (a_key, b_key, a_new) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        keys.keep(a, "one", a_key);
        keys.keep(b, "two", b_key);
        assert_eq!(
            keys.key_for(a, "one"),
            Some(a_key),
            "B's send keeps A's key"
        );
        keys.keep(a, "three", a_new);
        assert_eq!(keys.key_for(a, "one"), None);
        assert_eq!(keys.key_for(a, "three"), Some(a_new));
        assert_eq!(keys.key_for(b, "two"), Some(b_key));
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn an_answer_clears_that_session_and_no_other() {
        let mut keys = UnsentContinueKeys::default();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        keys.keep(a, "one", Uuid::new_v4());
        keys.keep(b, "two", Uuid::new_v4());
        keys.clear(a);
        assert!(!keys.matches(a, "one"));
        assert!(keys.matches(b, "two"));
    }

    #[test]
    fn a_kept_key_that_is_then_answered_never_evicts_another_sessions_key() {
        let mut keys = UnsentContinueKeys::default();
        let held: Vec<Uuid> = (0..MAX_KEPT).map(|_| Uuid::new_v4()).collect();
        for session in &held {
            keys.keep(*session, "text", Uuid::new_v4());
        }
        let ninth = Uuid::new_v4();
        keys.keep(ninth, "text", Uuid::new_v4());
        assert!(
            held.iter().all(|session| keys.matches(*session, "text")),
            "the in-flight ninth send holds its key without evicting"
        );
        keys.clear(ninth);
        assert_eq!(keys.len(), MAX_KEPT);
        assert!(held.iter().all(|session| keys.matches(*session, "text")));
    }

    #[test]
    fn a_ninth_key_kept_on_an_unknown_outcome_drops_the_oldest_first() {
        let mut keys = UnsentContinueKeys::default();
        let sessions: Vec<Uuid> = (0..MAX_KEPT + 1).map(|_| Uuid::new_v4()).collect();
        for session in &sessions {
            keys.keep(*session, "text", Uuid::new_v4());
        }
        keys.trim_to_bound();
        assert_eq!(keys.len(), MAX_KEPT);
        assert!(!keys.matches(sessions[0], "text"));
        assert!(keys.matches(sessions[1], "text"));
        assert!(keys.matches(sessions[MAX_KEPT], "text"));
    }

    #[test]
    fn the_store_never_holds_more_than_the_bound_and_one_in_flight_entry() {
        let mut keys = UnsentContinueKeys::default();
        let sessions: Vec<Uuid> = (0..MAX_KEPT + 3).map(|_| Uuid::new_v4()).collect();
        for session in &sessions {
            keys.keep(*session, "text", Uuid::new_v4());
        }
        assert_eq!(keys.len(), MAX_KEPT + 1);
        assert!(!keys.matches(sessions[0], "text"));
        assert!(!keys.matches(sessions[1], "text"));
        assert!(keys.matches(sessions[2], "text"));
        assert!(keys.matches(sessions[MAX_KEPT + 2], "text"));
    }
}
