pub use rsid_store_archive::store::cold_archive::candidates::*;

/// Every foreign key into `conversation_events(id)` other than provenance
/// (`(table, column)`). A test compares it with `pragma_foreign_key_list`, so a
/// new reference cannot go unnoticed: a referenced row must stay live (`RESTRICT`
/// would refuse the move, `CASCADE` would silently delete the referencing row).
#[cfg(test)]
pub const EVENT_FK_REFERENCES: [(&str, &str); 3] = [
    ("agent_message_delivery_attempts", "acknowledged_event_id"),
    (
        "agent_message_provider_request_effects",
        "evidence_event_id",
    ),
    ("pending_question_publications", "conversation_event_id"),
];

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    /// #6860: H20 keeps a recent Claude usage-limit refusal, the source of the
    /// Claude hold, live like a Codex one; another stop reason or an old
    /// refusal is not held.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_usage_limit_window_holds_a_recent_claude_refusal() {
        use super::usage_limit_window_hold;
        use chrono::{Duration, TimeZone, Utc};
        let store = crate::store::Store::open_in_memory().unwrap();
        let refused_at = Utc.with_ymd_and_hms(2026, 11, 11, 22, 51, 0).unwrap();
        let session = |stop: &str| {
            let mut session = crate::test_support::make_test_session();
            session.id = uuid::Uuid::new_v4();
            session.stop_reason = Some(stop.into());
            session.updated_at = refused_at;
            store.insert_session(&session).unwrap();
            session.id.to_string()
        };
        let refused =
            session(crate::store_support::provider_defaults::PROVIDER_USAGE_LIMIT_STOP_REASON);
        let finished = session("success");
        let now = refused_at + Duration::days(1);
        assert!(usage_limit_window_hold(&store.conn, &refused, now).unwrap());
        assert!(!usage_limit_window_hold(&store.conn, &finished, now).unwrap());
        let later = refused_at + Duration::days(30);
        assert!(!usage_limit_window_hold(&store.conn, &refused, later).unwrap());
    }
}
