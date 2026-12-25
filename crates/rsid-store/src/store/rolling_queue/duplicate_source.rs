//! #5675: the queue-wide duplicate-source rule and the refusal that names the
//! live entry.
//!
//! The rule is unchanged from #1007 S1: a source commit has at most one live
//! entry (`queued`, `admitted` or `gating`) in the whole queue, whatever its
//! project, caller or key; only the entry the call supersedes is exempt. A
//! terminal entry (`published`, `refused`, `failed`, `superseded`) never
//! blocks a new key. The same `(caller, key)` replays its own entry before the
//! rule is reached, and a refusal records nothing.
//!
//! Root cause of #5675's "refused yet recorded" reports: no call did both.
//! Each entry the reports name carries the daemon's Issue-worker auto-enqueue
//! key (`auto-issue:<worker>:<version>`, #4080), which enqueues as the
//! appointed manager. The manager's own call for the same commit came second,
//! under its own key, met this rule and got a bare code, so the daemon's entry
//! looked like the manager's refused call had been recorded.

use super::*;
use rsi_common::rolling_queue::QUEUE_AUTO_ISSUE_KEY_PREFIX;

/// The oldest live entry carrying `commit`, other than `except`, with its key.
pub(super) fn live_entry_for_source(
    tx: &Transaction<'_>,
    commit: &str,
    except: Option<Uuid>,
) -> Result<Option<(EntryRow, String)>> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT {ENTRY_COLUMNS}, idempotency_key FROM rolling_queue_entries \
                 WHERE source_commit=?1 AND state IN ('queued','admitted','gating') \
                   AND (?2 IS NULL OR id!=?2) \
                 ORDER BY sequence LIMIT 1"
            ),
            params![commit, except.map(|id| id.to_string())],
            |row| Ok((map_entry(row)?, row.get::<_, String>("idempotency_key")?)),
        )
        .optional()?)
}

impl Store {
    /// `queue_duplicate_source` for `new`, naming `live`. The id, state and
    /// enqueuer are named when the caller may read the entry (its own
    /// lineage's, its manager scope's, or its own project's); the key only
    /// when the entry is the caller's own.
    pub(super) fn duplicate_source_refusal(
        &self,
        new: &NewQueueEntry,
        live: &EntryRow,
        live_key: &str,
    ) -> Result<DaemonError> {
        let scope = self.rolling_queue_scope(new.source_session_id)?;
        let entry = &live.entry;
        let own = scope.lineage.contains(&entry.source_session_id)
            || live
                .wake_session_id
                .is_some_and(|wake| scope.lineage.contains(&wake));
        let project = live
            .project_id
            .as_deref()
            .and_then(|project| Uuid::parse_str(project).ok());
        let readable = own
            || project.is_some_and(|project| {
                scope.read.contains(&project) || new.project_id == Some(project)
            });
        let source = &new.source_commit;
        if !readable {
            return Ok(refused(&format!(
                "{QUEUE_DUPLICATE_SOURCE}: source {source} already has a live entry outside your queue scope; no entry was recorded for this call; a new key enqueues this commit only after that entry settles"
            )));
        }
        let by = if own && live_key.starts_with(QUEUE_AUTO_ISSUE_KEY_PREFIX) {
            format!(
                "enqueued for your seat by the daemon's Issue-worker auto-enqueue under key {live_key}"
            )
        } else if own {
            format!("enqueued by you under key {live_key}")
        } else {
            format!("enqueued by session {}", entry.source_session_id)
        };
        Ok(refused(&format!(
            "{QUEUE_DUPLICATE_SOURCE}: source {source} already has live entry {} (state {}, enqueued {}) {by}; no entry was recorded for this call; follow entry {} (AgentListRollingQueue); a new key enqueues this commit only after it settles",
            entry.id,
            entry.state.as_str(),
            entry.enqueued_at,
            entry.id,
        )))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    use super::super::*;
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    use rsi_common::rolling_queue::QUEUE_AUTO_ISSUE_KEY_PREFIX;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn new_entry(session: Uuid, commit: char, key: &str) -> NewQueueEntry {
        NewQueueEntry {
            project_id: Some(Uuid::from_u128(0x5675)),
            repo_path: "/tmp/repo".into(),
            source_commit: commit.to_string().repeat(40),
            source_session_id: session,
            owner_epic_id: None,
            binding: RollingQueueBinding::Unbound,
            work_key: None,
            migration_version: None,
            hot_files: Vec::new(),
            test_filters: vec!["rsid=rolling_queue".into()],
            fixes_tests: Vec::new(),
            idempotency_key: key.into(),
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    fn entry_count(store: &Store) -> i64 {
        store
            .conn
            .query_row("SELECT COUNT(*) FROM rolling_queue_entries", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    /// Invariant: the same caller and key replays the original entry, as
    /// `replayed: true`, and records no second row.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_same_key_replay_returns_the_original_entry_5675() {
        let store = Store::open_in_memory().unwrap();
        let caller = Uuid::new_v4();
        let new = new_entry(caller, 'a', "pm-land-a");
        let (first, replayed) = store
            .enqueue_rolling_queue_source(&new, Utc::now())
            .unwrap();
        assert!(!replayed);
        let (again, replayed) = store
            .enqueue_rolling_queue_source(&new, Utc::now())
            .unwrap();
        assert!(replayed);
        assert_eq!(again.id, first.id);
        assert_eq!(again, first);
        assert_eq!(entry_count(&store), 1);
    }

    /// Invariant: a different key for a source with a live entry of the
    /// caller's is refused naming that entry's id and state and the key it
    /// was recorded under, and records nothing.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_different_key_while_live_is_refused_naming_the_live_entry_5675() {
        let store = Store::open_in_memory().unwrap();
        let caller = Uuid::new_v4();
        let (live, _) = store
            .enqueue_rolling_queue_source(&new_entry(caller, 'a', "pm-land-a"), Utc::now())
            .unwrap();
        let error = store
            .enqueue_rolling_queue_source(&new_entry(caller, 'a', "pm-land-a-retry"), Utc::now())
            .unwrap_err()
            .to_string();
        assert!(error.contains(QUEUE_DUPLICATE_SOURCE), "{error}");
        assert!(error.contains(&live.id.to_string()), "{error}");
        assert!(error.contains("state queued"), "{error}");
        assert!(
            error.contains("enqueued by you under key pm-land-a;"),
            "{error}"
        );
        assert!(error.contains("no entry was recorded"), "{error}");
        assert_eq!(entry_count(&store), 1);
        assert!(
            store
                .get_rolling_queue_entry_by_key(caller, "pm-land-a-retry")
                .unwrap()
                .is_none()
        );

        // A gating entry is still live and is named with its state.
        store
            .claim_next_rolling_queue_entry(Utc::now())
            .unwrap()
            .unwrap();
        let error = store
            .enqueue_rolling_queue_source(&new_entry(caller, 'a', "pm-land-a-third"), Utc::now())
            .unwrap_err()
            .to_string();
        assert!(error.contains(&live.id.to_string()), "{error}");
        assert!(error.contains("state gating"), "{error}");
        assert_eq!(entry_count(&store), 1);
    }

    /// The kept rule: once the live entry is terminal (here refused, then
    /// published), a new key enqueues the same source again.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_terminal_entry_does_not_block_a_new_key_5675() {
        let store = Store::open_in_memory().unwrap();
        let caller = Uuid::new_v4();
        for (key, state, outcome) in [
            (
                "first",
                RollingQueueEntryState::Refused,
                RollingQueueOutcome {
                    refusal: Some("gate_failed".into()),
                    ..RollingQueueOutcome::default()
                },
            ),
            (
                "second",
                RollingQueueEntryState::Published,
                RollingQueueOutcome {
                    landed_sha: Some("f".repeat(40)),
                    ..RollingQueueOutcome::default()
                },
            ),
        ] {
            let (entry, replayed) = store
                .enqueue_rolling_queue_source(&new_entry(caller, 'b', key), Utc::now())
                .unwrap();
            assert!(!replayed);
            let claimed = store
                .claim_next_rolling_queue_entry(Utc::now())
                .unwrap()
                .unwrap();
            assert_eq!(claimed.entry.id, entry.id);
            store
                .settle_rolling_queue_entry(entry.id, state, &outcome, Utc::now())
                .unwrap()
                .unwrap();
        }
        let (third, replayed) = store
            .enqueue_rolling_queue_source(&new_entry(caller, 'b', "third"), Utc::now())
            .unwrap();
        assert!(!replayed);
        assert_eq!(third.state, RollingQueueEntryState::Queued);
        assert_eq!(entry_count(&store), 3);
    }

    /// The #5675 race, replayed: the daemon's Issue-worker auto-enqueue
    /// records the source as the manager under its `auto-issue:` key; the
    /// manager's own first call, under its own key, then meets the live entry.
    /// That call is refused and records nothing; the refusal names the auto
    /// entry and its key, so the manager follows it instead of reading the
    /// entry as its own refused call. A replay of either key returns its own
    /// answer.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_manager_call_after_an_auto_enqueue_names_the_auto_entry_5675() {
        let store = Store::open_in_memory().unwrap();
        let manager = Uuid::new_v4();
        let auto_key = format!(
            "{QUEUE_AUTO_ISSUE_KEY_PREFIX}{}:1:{}",
            Uuid::new_v4(),
            Uuid::new_v4()
        );
        let (auto, replayed) = store
            .enqueue_rolling_queue_source(&new_entry(manager, 'c', &auto_key), Utc::now())
            .unwrap();
        assert!(!replayed);
        let manual = new_entry(manager, 'c', "pm-land-5668-cccccccc");
        let error = store
            .enqueue_rolling_queue_source(&manual, Utc::now())
            .unwrap_err()
            .to_string();
        assert!(error.contains(QUEUE_DUPLICATE_SOURCE), "{error}");
        assert!(error.contains(&auto.id.to_string()), "{error}");
        assert!(
            error.contains("by the daemon's Issue-worker auto-enqueue"),
            "{error}"
        );
        assert!(error.contains(&auto_key), "{error}");
        assert_eq!(entry_count(&store), 1);
        assert!(
            store
                .get_rolling_queue_entry_by_key(manager, &manual.idempotency_key)
                .unwrap()
                .is_none()
        );
        let (again, replayed) = store
            .enqueue_rolling_queue_source(&new_entry(manager, 'c', &auto_key), Utc::now())
            .unwrap();
        assert!(replayed);
        assert_eq!(again.id, auto.id);
    }

    /// Another session of the same project learns the entry's id and
    /// enqueuer but not its key; a caller with no reach into the entry's
    /// project learns neither.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_refusal_names_the_entry_only_within_the_callers_reach_5675() {
        let store = Store::open_in_memory().unwrap();
        let owner = Uuid::new_v4();
        let (live, _) = store
            .enqueue_rolling_queue_source(&new_entry(owner, 'd', "owner-key"), Utc::now())
            .unwrap();
        let peer = store
            .enqueue_rolling_queue_source(&new_entry(Uuid::new_v4(), 'd', "peer-key"), Utc::now())
            .unwrap_err()
            .to_string();
        assert!(peer.contains(&live.id.to_string()), "{peer}");
        assert!(
            peer.contains(&format!("enqueued by session {owner}")),
            "{peer}"
        );
        assert!(!peer.contains("owner-key"), "{peer}");

        let foreign = NewQueueEntry {
            project_id: Some(Uuid::from_u128(0x5676)),
            ..new_entry(Uuid::new_v4(), 'd', "foreign-key")
        };
        let outside = store
            .enqueue_rolling_queue_source(&foreign, Utc::now())
            .unwrap_err()
            .to_string();
        assert!(outside.contains(QUEUE_DUPLICATE_SOURCE), "{outside}");
        assert!(outside.contains("outside your queue scope"), "{outside}");
        assert!(!outside.contains(&live.id.to_string()), "{outside}");
        assert_eq!(entry_count(&store), 1);
    }
}
